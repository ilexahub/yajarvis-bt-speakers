// SPDX-License-Identifier: GPL-3.0-or-later

//! Держит Bluetooth-колонку, пока на неё идёт музыка Алисы, и смешивает с ней звук Джарвиса.
//!
//! Алиса следит за Bluetooth сама. Стоит на колонке появиться звуку, она решает, что через Станцию заиграл
//! телефон, забирает себе внимание и останавливает свою музыку — ту самую, которую мы на колонку и вывели.
//! Помогает одно: занять колонку, пока Алиса молчит, и не отпускать. Поэтому здесь один непрерывный поток:
//! пока музыки нет, идёт тишина. Заранее, потому что на «дальше» и «продолжи» трек начинается без
//! предупреждения. А если музыка уже звучит на Станции, колонку не трогаем: иначе она оборвалась бы.
//! Джарвису колонку тоже не уступаем, а играем его сами: каждая передача выглядела бы как новый телефон.
//!
//! Процесс запускает плагин. Звук сюда приносят `bt-speakers alice` и `bt-speakers tee`: сообщают свой номер,
//! и дальше мы читаем прямо из канала, в который пишет Алиса или ядро.

use crate::{
    alice::{note, player_log},
    alsa::ROUTE,
    tee::{self, STATION},
};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::OpenOptionsExt,
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

/// Музыку Алиса всегда сводит в такой вид.
pub const RATE: &str = "48000";
pub const CHANNELS: &str = "2";
pub const FORMAT: &str = "S16_LE";

const TICK: Duration = Duration::from_millis(20);
const FRAME: usize = 960 * 4;
/// На сколько отдаём звук вперёд. Больше — позже сработает «пауза».
const AHEAD: Duration = Duration::from_millis(60);
/// Музыка звучала совсем недавно: колонку не уступаем.
const FRESH: Duration = Duration::from_millis(400);
/// Столько колонка ждёт звук: после запуска и после последнего трека или ответа.
const HOLD: Duration = Duration::from_secs(30 * 60);
/// За это время понятно, готовится трек заранее или уже начинается.
const SETTLED: Duration = Duration::from_millis(150);
/// Как часто заглядывать в журнал проигрывателя Алисы.
const LOOK: Duration = Duration::from_millis(200);

/// Столько звук идёт от нас до колонки. Ядро должно узнать о конце ответа, когда он отзвучал.
const WAY: Duration = Duration::from_millis(330);
/// Музыку Джарвиса ядро присылает порциями по 125 мс точно в темпе игры. Начинаем с запасом: набралось
/// столько звука или прошло столько времени. Больше `STORE` вперёд не читаем.
const ENOUGH: Duration = Duration::from_millis(300);
const PATIENCE: Duration = Duration::from_millis(180);
const STORE: Duration = Duration::from_millis(500);
/// Под голос Джарвиса музыка Алисы становится тише во столько раз и ещё столько ждёт продолжения.
const DUCK: f32 = 0.25;
const DUCK_HOLD: Duration = Duration::from_millis(700);

/// Ответы: трек доигран; играй сам, на Станции.
const DONE: u8 = b'E';
const REFUSED: u8 = b'S';

fn socket(route: &Path) -> PathBuf {
    route.with_file_name("alice.sock")
}

fn connect(route: &Path, hello: &str) -> Option<UnixStream> {
    let mut stream = UnixStream::connect(socket(route)).ok()?;
    stream.write_all(hello.as_bytes()).ok()?;
    Some(stream)
}

/// Отдать музыку Алисы на колонку. `true` — доиграна, `false` — играть придётся на Станции.
pub fn play(route: &Path) -> bool {
    let Some(mut stream) = connect(route, &format!("A {}\n", std::process::id())) else { return false };
    let mut answer = [0];
    // Если держатель упал, прочитать не выйдет ничего.
    stream.read(&mut answer).is_ok_and(|n| n == 1) && answer[0] == DONE
}

/// Отдать звук Джарвиса. None: держателя нет или такой звук он не понимает, играть надо самим.
/// Иначе ждём ответа через [`answered`].
pub fn join(route: &Path, rate: u32, channels: u32) -> Option<UnixStream> {
    let stream = connect(route, &format!("J {} {rate} {channels}\n", std::process::id()))?;
    stream.set_read_timeout(Some(Duration::from_millis(20))).ok()?;
    Some(stream)
}

/// Some(true) — отзвучало, Some(false) — играть надо самим, None — ещё идёт.
pub fn answered(stream: &mut UnixStream) -> Option<bool> {
    let mut answer = [0];
    match stream.read(&mut answer) {
        Ok(n) => Some(n == 1 && answer[0] == DONE),
        Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted) => None,
        Err(_) => Some(false),
    }
}

/// Джарвису нужна колонка. Она свободна, пока живо соединение, если только Алиса не играет прямо сейчас.
pub fn ask(route: &Path) -> Option<UnixStream> {
    connect(route, "Y\n")
}

/// Чей-то звук, который надо сыграть.
struct Sound {
    stream: UnixStream,
    pipe: File,
    jarvis: bool,
    channels: usize,
    /// Во сколько раз частота ниже нашей.
    slower: usize,
    /// Последний кадр прошлой порции: от него начинается плавный переход к следующей.
    edge: [i16; 2],
    rest: Vec<u8>,
    /// Когда звук был в последний раз.
    heard: Option<Instant>,
    born: Instant,
    /// Сколько раз подряд не хватило звука на полную порцию.
    short: u32,
    /// Когда начал копиться запас. None: он набран, звук идёт.
    saving: Option<Instant>,
    flows: bool,
    /// Канал закрыт, больше ничего не будет.
    ended: bool,
    /// Ответ отправлен.
    answered: bool,
}

impl Sound {
    /// `hello`: номер процесса, а для Джарвиса ещё частота и число каналов.
    fn new(stream: UnixStream, jarvis: bool, hello: &str) -> Option<Self> {
        let words: Vec<usize> = hello.split_whitespace().map(|w| w.parse().ok()).collect::<Option<_>>()?;
        let (pid, rate, channels) = match (jarvis, words.as_slice()) {
            (false, [pid]) => (*pid, 48_000, 2),
            (true, [pid, rate, channels]) => (*pid, *rate, *channels),
            _ => return None,
        };
        if !(8_000..=48_000).contains(&rate) || 48_000 % rate != 0 || !(1..=2).contains(&channels) {
            return None;
        }
        let pipe = File::options().read(true).custom_flags(libc::O_NONBLOCK).open(format!("/proc/{pid}/fd/0")).ok()?;
        let (slower, born) = (48_000 / rate, Instant::now());
        Some(Self { stream, pipe, jarvis, channels, slower, edge: [0; 2], rest: vec![], heard: None, born, short: 0, saving: None, flows: false, ended: false, answered: false })
    }

    fn ready(&self) -> bool {
        let mut poll = libc::pollfd { fd: self.pipe.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        !self.rest.is_empty() || unsafe { libc::poll(&mut poll, 1, 0) } > 0
    }

    fn bytes(&self, time: Duration) -> usize {
        (time.as_millis() as usize * 48 / self.slower) * 2 * self.channels
    }

    /// Дочитать, что пришло, но не больше `limit` байт впрок.
    fn fill(&mut self, limit: usize) {
        let mut buf = [0; 4096];
        while self.rest.len() < limit && !self.ended {
            let room = buf.len().min(limit - self.rest.len());
            match self.pipe.read(&mut buf[..room]) {
                Ok(0) => self.ended = true,
                Ok(n) => self.rest.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => self.ended = true,
            }
        }
    }

    /// Следующие 20 мс.
    fn next(&mut self) -> Option<Vec<i16>> {
        let size = self.bytes(TICK);
        if self.jarvis {
            self.fill(self.bytes(STORE));
            if !self.flows && !self.rest.is_empty() {
                let since = *self.saving.get_or_insert_with(Instant::now);
                self.flows = self.ended || self.rest.len() >= self.bytes(ENOUGH) || since.elapsed() >= PATIENCE;
            }
            if !self.flows {
                return None;
            }
            if self.rest.len() < size && !self.ended {
                // Звук прервался. Что осталось, доигрываем, а дальше снова копим запас.
                (self.flows, self.saving) = (false, None);
            }
        } else {
            // Алиса пишет впрок сама. Лишнего не берём: на столько опоздала бы «пауза».
            self.fill(size);
            if self.rest.len() < size && !self.ended && self.short < 3 {
                // Остаток обычно уже в пути.
                self.short += 1;
                return None;
            }
            self.short = 0;
        }
        if self.rest.is_empty() {
            return None;
        }
        self.heard = Some(Instant::now());
        let mut raw: Vec<u8> = self.rest.drain(..size.min(self.rest.len())).collect();
        raw.resize(size, 0);
        Some(self.convert(&raw))
    }

    /// В стерео и к 48 кГц: между соседними отсчётами — прямая.
    fn convert(&mut self, raw: &[u8]) -> Vec<i16> {
        let samples: Vec<i16> = raw.chunks_exact(2).map(|s| i16::from_le_bytes([s[0], s[1]])).collect();
        let mut out = Vec::with_capacity(FRAME / 2);
        for frame in samples.chunks_exact(self.channels) {
            let now = [frame[0], frame[self.channels - 1]];
            for step in 1..=self.slower as i32 {
                for (from, to) in self.edge.iter().zip(now) {
                    let (from, to) = (i32::from(*from), i32::from(to));
                    out.push((from + (to - from) * step / self.slower as i32) as i16);
                }
            }
            self.edge = now;
        }
        out
    }

    fn answer(&mut self, answer: u8) {
        let _ = self.stream.write_all(&[answer]);
        self.answered = true;
    }
}

/// Что сейчас звучит у Алисы, судя по журналу её проигрывателя.
#[derive(Default)]
pub struct Scene {
    process: String,
    music: HashSet<String>,
    voice: HashSet<String>,
}

impl Scene {
    /// Журнал короткий и перезаписывается, поэтому помним и то, чего в нём уже нет.
    pub fn read(&mut self, log: &str) {
        for line in log.lines() {
            let Some((head, event)) = line.split_once("] Notification: ") else { continue };
            let Some((kind, rest)) = head.rsplit_once('[').and_then(|(_, player)| player.split_once(' ')) else { continue };
            let Some(mark) = rest.split_once("mark=").and_then(|(_, mark)| mark.split(' ').next()) else { continue };
            let process = head.split(':').next().unwrap_or("");
            if self.process != process {
                *self = Self { process: process.to_owned(), ..Self::default() };
            }
            let set = match kind {
                "audio" => &mut self.music,
                "voice" => &mut self.voice,
                _ => continue,
            };
            match event.trim() {
                "Start" | "Resumed" | "Playing" => {
                    set.insert(mark.to_owned());
                }
                "Paused" | "Stopped" | "End" => {
                    set.remove(mark);
                }
                _ => {}
            }
        }
    }
}

/// Соединение ещё живо.
pub fn alive(stream: &UnixStream) -> bool {
    let mut byte = [0u8];
    let flags = libc::MSG_PEEK | libc::MSG_DONTWAIT;
    let n = unsafe { libc::recv(stream.as_raw_fd(), byte.as_mut_ptr().cast(), 1, flags) };
    n > 0 || n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock
}

fn hello(stream: &mut UnixStream) -> Option<String> {
    stream.set_read_timeout(Some(Duration::from_millis(200))).ok()?;
    let mut line = vec![];
    let mut byte = [0];
    while line.len() < 32 && stream.read(&mut byte).ok()? == 1 {
        if byte[0] == b'\n' {
            return String::from_utf8(line).ok();
        }
        line.push(byte[0]);
    }
    None
}

/// Раздача с одним нескончаемым потоком.
struct Hold {
    child: Child,
    /// До какого времени звук уже отдан.
    until: Instant,
}

impl Hold {
    fn open(route: &Path) -> io::Result<Self> {
        let mut command = Command::new(std::env::current_exe()?);
        command.arg("tee").arg(route).args([STATION, "a2dp", RATE, CHANNELS, FORMAT]);
        command.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
        tee::die_together(&mut command, libc::SIGKILL);
        let child = command.spawn()?;
        Ok(Self { child, until: Instant::now() })
    }
    fn write(&mut self, chunk: &[u8]) -> io::Result<()> {
        self.child.stdin.as_mut().ok_or(io::ErrorKind::BrokenPipe)?.write_all(chunk)?;
        self.until += TICK;
        Ok(())
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        // Кончилась тишина, дослушивать нечего, а колонку ждут.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Сложить порции. Музыка Алисы стихает под Джарвиса и возвращается плавно, чтобы не щёлкало.
#[derive(Default)]
struct Mixer {
    spoke: Option<Instant>,
    quiet: f32,
}

impl Mixer {
    fn mix(&mut self, alice: &[Vec<i16>], jarvis: &[Vec<i16>]) -> Vec<u8> {
        if alice.is_empty() && jarvis.is_empty() && self.quiet == 0.0 {
            return vec![0; FRAME];
        }
        if jarvis.iter().flatten().any(|s| s.unsigned_abs() > 300) {
            self.spoke = Some(Instant::now());
        }
        let duck = self.spoke.is_some_and(|at| at.elapsed() < DUCK_HOLD);
        let (from, to) = (self.quiet, if duck { (self.quiet + 0.2).min(1.0) } else { (self.quiet - 0.05).max(0.0) });
        self.quiet = to;
        let count = FRAME / 2;
        let mut out = Vec::with_capacity(FRAME);
        for i in 0..count {
            let quiet = from + (to - from) * (i / 2) as f32 / (count / 2) as f32;
            let gain = 1.0 - quiet * (1.0 - DUCK);
            let music: i32 = alice.iter().map(|chunk| i32::from(chunk[i])).sum();
            let music = if quiet == 0.0 { music } else { (music as f32 * gain) as i32 };
            let voice: i32 = jarvis.iter().map(|chunk| i32::from(chunk[i])).sum();
            out.extend_from_slice(&((music + voice).clamp(i16::MIN.into(), i16::MAX.into()) as i16).to_le_bytes());
        }
        out
    }
}

/// `hub`: рабочая папка — данные плагина.
pub fn run() {
    let route = std::env::current_dir().unwrap_or_default().join(ROUTE);
    let path = socket(&route);
    let _ = fs::remove_file(&path);
    let listener = match UnixListener::bind(&path) {
        Ok(listener) => listener,
        Err(e) => return note(&format!("держатель колонки не запустился: {e}")),
    };
    let _ = listener.set_nonblocking(true);

    let mut sounds: Vec<Sound> = vec![];
    // Кому нужна вся колонка: этот звук мы сыграть не можем.
    let mut guests: Vec<UnixStream> = vec![];
    let mut hold: Option<Hold> = None;
    let mut mixer = Mixer::default();
    let mut last = Instant::now();
    let mut failures = 0;
    let mut scene = Scene::default();
    let mut looked: Option<Instant> = None;
    let mut wanted = true;
    let patience = std::env::var("BT_SPEAKERS_HOLD_MS").ok().and_then(|v| v.parse().ok()).map_or(HOLD, Duration::from_millis);
    loop {
        while let Ok((mut stream, _)) = listener.accept() {
            let _ = stream.set_nonblocking(false);
            match hello(&mut stream).as_deref().map(|h| h.split_at(1)) {
                Some((kind @ ("A" | "J"), rest)) => match Sound::new(stream, kind == "J", rest) {
                    Some(new) => sounds.push(new),
                    // Соединение закрыто, и он сыграет сам.
                    None => note(&format!("не понимаю звук {kind}{rest}")),
                },
                Some(("Y", _)) => guests.push(stream),
                _ => {}
            }
        }
        guests.retain(alive);
        sounds.retain(|s| alive(&s.stream));
        let now = Instant::now();
        if let Some(at) = sounds.iter().map(|s| s.heard.unwrap_or(s.born)).max() {
            last = last.max(at);
        }
        let playing = sounds.iter().any(|s| s.heard.is_some_and(|at| at.elapsed() < FRESH));
        let mine = |s: &&Sound| !s.jarvis;
        let look = looked.is_none_or(|at| at.elapsed() > LOOK);
        if look {
            looked = Some(now);
            // «Переключись на Spotify»: музыка Алисы на колонку больше не идёт.
            wanted = tee::alice_allowed(&route);
        }
        if hold.is_some() && !guests.is_empty() && !playing {
            note("колонка уступлена Джарвису");
            hold = None;
        } else if hold.is_some() && last.elapsed() > patience {
            note("колонка больше не нужна");
            hold = None;
        } else if hold.is_none() && guests.is_empty() && failures < 3 && last.elapsed() < patience {
            let speaks = sounds.iter().any(|s| s.jarvis);
            let calm = look && sounds.iter().filter(mine).all(|m| !m.ready() && m.born.elapsed() > SETTLED) && {
                scene.read(&player_log());
                // Трек готов, а Алиса ещё договаривает «Включаю»: прошлая музыка всё равно сейчас сменится.
                scene.music.is_empty() || sounds.iter().any(|s| !s.jarvis) && !scene.voice.is_empty()
            };
            if speaks || calm {
                match Hold::open(&route) {
                    Ok(new) => {
                        note(if speaks { "колонка занята для Джарвиса" } else { "колонка занята для музыки Алисы" });
                        hold = Some(new);
                    }
                    Err(_) => failures += 1,
                }
            }
        }

        if let Some(held) = &mut hold {
            // Процессу не давали работать: догонять незачем, иначе звук накопился бы впереди.
            held.until = held.until.max(now);
            let mut result = Ok(());
            while result.is_ok() && held.until < now + AHEAD {
                let mut take = |jarvis: bool| sounds.iter_mut().filter(|s| s.jarvis == jarvis && (jarvis || wanted)).filter_map(Sound::next).collect::<Vec<_>>();
                let (jarvis, alice) = (take(true), take(false));
                result = held.write(&mixer.mix(&alice, &jarvis));
            }
            if result.is_err() {
                note("раздача прервалась");
                hold = None;
                failures += 1;
            } else if playing {
                failures = 0;
            }
        }
        for s in &mut sounds {
            if s.ended && s.rest.is_empty() {
                // Алиса ждёт закрытия, чтобы начать следующий трек, а ядро по нему судит, что ответ отзвучал.
                if !s.jarvis || s.heard.is_none_or(|at| at.elapsed() > WAY) {
                    s.answer(DONE);
                }
            } else if !s.jarvis && s.ready() && (!wanted || hold.is_none() && s.born.elapsed() > SETTLED) {
                // Занять колонку сейчас — значит оборвать трек. Пусть играет на Станции, а на паузе перейдёт.
                note(if wanted { "трек начался раньше, чем занята колонка → Станция" } else { "музыка Алисы отключена → Станция" });
                s.answer(REFUSED);
            } else if s.jarvis && hold.is_none() && (failures >= 3 || !guests.is_empty()) {
                s.answer(REFUSED);
            }
        }
        sounds.retain(|s| !s.answered);
        if sounds.is_empty() && failures >= 3 && last.elapsed() > LOOK * 25 {
            failures = 0;
        }
        thread::sleep(if hold.is_some() { TICK / 2 } else { TICK });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn music_steps_back_for_the_voice() {
        let (music, voice) = (vec![vec![8000i16; FRAME / 2]], vec![vec![1000i16; FRAME / 2]]);
        let mut mixer = Mixer::default();
        let last = |bytes: &[u8]| i16::from_le_bytes([bytes[FRAME - 2], bytes[FRAME - 1]]);
        // Без голоса музыка не меняется ни на единицу.
        assert!(mixer.mix(&music, &[]).chunks_exact(2).all(|s| i16::from_le_bytes([s[0], s[1]]) == 8000));
        let levels: Vec<i16> = (0..8).map(|_| last(&mixer.mix(&music, &voice))).collect();
        assert!(levels.windows(2).all(|w| w[1] <= w[0] && w[0] - w[1] < 1300), "{levels:?}");
        assert_eq!(levels[7], 3000);
        // Тишина от Джарвиса музыку не глушит.
        assert_eq!(last(&Mixer::default().mix(&music, &[vec![0; FRAME / 2]])), 8000);
        assert_eq!(last(&Mixer::default().mix(&[vec![30_000; FRAME / 2], vec![30_000; FRAME / 2]], &[])), i16::MAX);
    }

    #[test]
    fn brings_any_voice_to_one_format() {
        let (one, _two) = UnixStream::pair().unwrap();
        let null = File::open("/dev/null").unwrap();
        let mut voice = Sound { stream: one, pipe: null, jarvis: true, channels: 1, slower: 2, edge: [0; 2], rest: vec![], heard: None, born: Instant::now(), short: 0, saving: None, flows: false, ended: false, answered: false };
        let raw: Vec<u8> = [100i16, 300].iter().flat_map(|s| s.to_le_bytes()).collect();
        assert_eq!(voice.convert(&raw), [50, 50, 100, 100, 200, 200, 300, 300]);
        assert_eq!(voice.convert(&raw), [200, 200, 100, 100, 200, 200, 300, 300]);
    }

    #[test]
    fn knows_what_alice_plays() {
        let line = |process: &str, player: &str, event: &str| format!("[{process}:9] [2026-12-27 14:10:13.405] [media] [info] [p.cpp:1] [{player}] Notification: {event}\n");
        let mut scene = Scene::default();
        let state = |s: &Scene| (s.music.len(), s.voice.len());
        scene.read(&(line("7", "voice mark=V1 live", "Start") + &line("7", "audio stream=5 mark=A1", "Start")));
        assert_eq!(state(&scene), (1, 1));
        // Новый трек начался раньше, чем закончился прошлый. Сигналы не считаем.
        scene.read(&(line("7", "audio stream=6 mark=A2", "Start") + &line("7", "audio stream=5 mark=A1", "End") + &line("7", "file_player mark=F1", "Start")));
        assert_eq!(state(&scene), (1, 1));
        // Журнал перезаписан: о музыке в нём ничего, но она играет.
        scene.read(&line("7", "voice mark=V1 live", "Stopped"));
        assert_eq!(state(&scene), (1, 0));
        scene.read(&line("7", "audio stream=6 mark=A2", "Paused"));
        assert_eq!(state(&scene), (0, 0));
        // Проигрыватель перезапустился.
        scene.read(&line("7", "audio stream=6 mark=A2", "Resumed"));
        scene.read(&line("8", "voice mark=V2 live", "Start"));
        assert_eq!(state(&scene), (0, 1));
    }
}
