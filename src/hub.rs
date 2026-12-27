// SPDX-License-Identifier: GPL-3.0-or-later

//! Держит Bluetooth-колонку для музыки Алисы.
//!
//! Алиса следит за Bluetooth сама. Стоит на колонке появиться звуку, она решает, что через Станцию заиграл
//! телефон, забирает себе внимание и останавливает свою музыку — ту самую, которую мы на колонку и вывели.
//! Помогает одно: занять колонку, пока Алиса молчит, и не отпускать. Поэтому здесь один непрерывный поток:
//! пока музыки нет, идёт тишина. Заранее, потому что на «дальше» и «продолжи» трек начинается без
//! предупреждения. А если музыка уже звучит на Станции, колонку не трогаем: иначе она оборвалась бы.
//!
//! Процесс запускает плагин. Музыку сюда приносит `bt-speakers alice`: сообщает свой номер, и дальше мы
//! читаем прямо из канала, в который пишет Алиса.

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
/// Столько колонка ждёт музыку: после запуска и после последнего трека.
const HOLD: Duration = Duration::from_secs(30 * 60);
/// За это время понятно, готовится трек заранее или уже начинается.
const SETTLED: Duration = Duration::from_millis(150);
/// Как часто заглядывать в журнал проигрывателя Алисы.
const LOOK: Duration = Duration::from_millis(200);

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

/// Джарвису нужна колонка. Она свободна, пока живо соединение, если только Алиса не играет прямо сейчас.
pub fn ask(route: &Path) -> Option<UnixStream> {
    connect(route, "Y\n")
}

struct Music {
    stream: UnixStream,
    pipe: File,
    rest: Vec<u8>,
    /// Когда звук был в последний раз.
    heard: Option<Instant>,
    born: Instant,
    /// Сколько раз подряд не хватило звука на полную порцию.
    short: u32,
    /// Алиса закрыла канал.
    ended: bool,
}

impl Music {
    fn new(stream: UnixStream, pid: &str) -> Option<Self> {
        let pid: u32 = pid.parse().ok()?;
        let pipe = File::options().read(true).custom_flags(libc::O_NONBLOCK).open(format!("/proc/{pid}/fd/0")).ok()?;
        Some(Self { stream, pipe, rest: vec![], heard: None, born: Instant::now(), short: 0, ended: false })
    }

    fn ready(&self) -> bool {
        let mut poll = libc::pollfd { fd: self.pipe.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        !self.rest.is_empty() || unsafe { libc::poll(&mut poll, 1, 0) } > 0
    }

    /// Следующие 20 мс. Неполную порцию сначала придерживаем: остаток обычно уже в пути.
    fn next(&mut self) -> Option<Vec<u8>> {
        let mut buf = [0; FRAME];
        while self.rest.len() < FRAME && !self.ended {
            match self.pipe.read(&mut buf[..FRAME - self.rest.len()]) {
                Ok(0) => self.ended = true,
                Ok(n) => self.rest.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => self.ended = true,
            }
        }
        if self.rest.is_empty() || self.rest.len() < FRAME && !self.ended && self.short < 3 {
            self.short += 1;
            return None;
        }
        self.short = 0;
        self.heard = Some(Instant::now());
        let mut chunk = std::mem::take(&mut self.rest);
        chunk.resize(FRAME, 0);
        Some(chunk)
    }

    fn answer(&mut self, answer: u8) {
        let _ = self.stream.write_all(&[answer]);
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
fn alive(stream: &UnixStream) -> bool {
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

fn mix(into: &mut [u8], other: &[u8]) {
    for (a, b) in into.chunks_exact_mut(2).zip(other.chunks_exact(2)) {
        let sum = i16::from_le_bytes([a[0], a[1]]).saturating_add(i16::from_le_bytes([b[0], b[1]]));
        a.copy_from_slice(&sum.to_le_bytes());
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

    let mut music: Vec<Music> = vec![];
    let mut guests: Vec<UnixStream> = vec![];
    let mut hold: Option<Hold> = None;
    let mut last = Instant::now();
    let mut failures = 0;
    let mut scene = Scene::default();
    let mut looked: Option<Instant> = None;
    let patience = std::env::var("BT_SPEAKERS_HOLD_MS").ok().and_then(|v| v.parse().ok()).map_or(HOLD, Duration::from_millis);
    loop {
        while let Ok((mut stream, _)) = listener.accept() {
            let _ = stream.set_nonblocking(false);
            match hello(&mut stream).as_deref().map(|h| h.split_at(1)) {
                Some(("A", pid)) => match Music::new(stream, pid.trim()) {
                    Some(new) => music.push(new),
                    None => note("не открылся канал Алисы"),
                },
                Some(("Y", _)) => guests.push(stream),
                _ => {}
            }
        }
        guests.retain(alive);
        music.retain(|m| alive(&m.stream));
        let now = Instant::now();
        if let Some(at) = music.iter().map(|m| m.heard.unwrap_or(m.born)).max() {
            last = last.max(at);
        }
        let playing = music.iter().any(|m| m.heard.is_some_and(|at| at.elapsed() < FRESH));
        if hold.is_some() && !guests.is_empty() && !playing {
            note("колонка уступлена Джарвису");
            hold = None;
        } else if hold.is_some() && last.elapsed() > patience {
            note("колонка больше не нужна");
            hold = None;
        } else if hold.is_none()
            && guests.is_empty()
            && failures < 3
            && last.elapsed() < patience
            && looked.is_none_or(|at| at.elapsed() > LOOK)
            && music.iter().all(|m| !m.ready() && m.born.elapsed() > SETTLED)
        {
            looked = Some(now);
            scene.read(&player_log());
            // Трек готов, а Алиса ещё договаривает «Включаю»: прошлая музыка всё равно сейчас сменится.
            let next = !music.is_empty() && !scene.voice.is_empty();
            if scene.music.is_empty() || next {
                match Hold::open(&route) {
                    Ok(new) => {
                        note("колонка занята для музыки Алисы");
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
                let mut chunk = vec![0; FRAME];
                music.iter_mut().filter_map(Music::next).for_each(|sound| mix(&mut chunk, &sound));
                result = held.write(&chunk);
            }
            if result.is_err() {
                note("раздача прервалась");
                hold = None;
                failures += 1;
            } else if playing {
                failures = 0;
            }
        }
        for m in &mut music {
            if m.ended && m.rest.is_empty() {
                m.answer(DONE);
            } else if hold.is_none() && m.ready() && (m.born.elapsed() > SETTLED || !guests.is_empty()) {
                // Занять колонку сейчас — значит оборвать трек. Пусть играет на Станции, а на паузе перейдёт.
                note("трек начался раньше, чем занята колонка → Станция");
                m.answer(REFUSED);
                m.ended = true;
                m.rest.clear();
            }
        }
        music.retain(|m| !m.ended || !m.rest.is_empty());
        if music.is_empty() && failures >= 3 && last.elapsed() > LOOK * 25 {
            failures = 0;
        }
        thread::sleep(if hold.is_some() { TICK / 2 } else { TICK });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
