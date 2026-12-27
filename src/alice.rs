// SPDX-License-Identifier: GPL-3.0-or-later

//! Музыка Алисы. Она играет на обычном устройстве ALSA `default`, и для её процессов мы подставляем вместо
//! него этот процесс (см. `alsa.rs`). Музыку отдаём на колонку (см. `hub.rs`), а голос, сигналы и таймеры
//! возвращаем на Станцию.
//!
//! Падать нельзя: Алиса пишет в наш канал и, если его закрыть, может замолчать совсем. Поэтому, что бы ни
//! случилось, читаем звук в темпе игры, а запасной путь всегда один — динамик Станции.

use crate::{
    hub,
    tee::{self, Format, STATION},
};
use std::{
    fs,
    io::{self, Read, Seek, Write},
    mem::ManuallyDrop,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::MetadataExt,
    },
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

/// Переменная окружения, по которой ALSA отличает процессы Алисы от Джарвиса. У разных прошивок она своя.
#[derive(Clone, Debug, PartialEq)]
pub struct Mark {
    pub key: String,
    pub value: String,
}
/// Пауза длиннее этой: отпускаем динамик.
const IDLE: Duration = Duration::from_secs(3);
/// Столько ждём, пока доиграет остаток.
const TAIL: Duration = Duration::from_secs(4);
const LOG: &str = "/tmp/bt-speakers-alice.log";
const LOG_LIMIT: u64 = 64 * 1024;
/// Журнал проигрывателя Алисы: только в нём видно, что именно зазвучало. И голос, и музыка приходят к нам
/// одинаковыми, в стерео и с одной частотой.
const PLAYER_LOG: &str = "/data/quasar/daemons_logs/mediad.log";
const PLAYING: &str = "State changed from GST_STATE_READY to GST_STATE_PAUSED";
/// Запись появляется почти одновременно с нашим запуском.
const EARLY: i64 = 40;
const LATE: i64 = 1000;

fn environ(pid: u32) -> Vec<(String, String)> {
    let raw = String::from_utf8_lossy(&fs::read(format!("/proc/{pid}/environ")).unwrap_or_default()).into_owned();
    raw.split('\0').filter_map(|v| v.split_once('=')).map(|(k, v)| (k.to_owned(), v.to_owned())).collect()
}

/// Переменная, которая есть у Алисы и которой нет у Джарвиса. Значение станет частью имени устройства ALSA,
/// поэтому точки и двоеточия в нём не годятся.
fn choose(alice: &[(String, String)], jarvis: &[(String, String)]) -> Option<Mark> {
    let word = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"/_-".contains(&b));
    // Библиотеки прошивки ядро указывает и своим программам, в том числе проигрывателю на Станции Мини.
    let fits = |(key, value): &&(String, String)| {
        !key.starts_with("LD_") && word(key) && word(value) && value != "none" && jarvis.iter().all(|(k, _)| k != key)
    };
    // Эти задаёт сама прошивка, остальные могли попасть случайно.
    let usual = ["MALLOC_ARENA_MAX", "GST_PLUGIN_PATH"];
    let rank = |key: &str| usual.iter().position(|k| *k == key).unwrap_or(usual.len());
    let (key, value) = alice.iter().filter(fits).min_by_key(|(key, _)| rank(key))?;
    Some(Mark { key: key.clone(), value: value.clone() })
}

/// Процесс Алисы, который играет музыку.
fn plays_music(pid: u32) -> bool {
    let raw = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    raw.split(|b| *b == 0).any(|arg| arg == b"--mediad")
}

/// Работает ли Алиса, и если да — как её узнать. `Err`: отличить её от Джарвиса не получится.
pub fn mark() -> Result<Option<Mark>, String> {
    let pids = fs::read_dir("/proc").into_iter().flatten().flatten();
    let mut pids = pids.filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok());
    let Some(pid) = pids.find(|pid| plays_music(*pid)) else { return Ok(None) };
    let jarvis = environ(std::os::unix::process::parent_id());
    choose(&environ(pid), &jarvis).map(Some).ok_or("её звук не отличить от звука Джарвиса".into())
}

/// Звуковой файл, который сейчас открыт у процесса: сигнал, таймер или будильник.
fn sound_file(pid: u32) -> Option<String> {
    let list = fs::read_dir(format!("/proc/{pid}/fd")).ok()?;
    list.flatten().filter_map(|e| fs::read_link(e.path()).ok()).find_map(|path| {
        let kind = path.extension()?.to_str()?.to_ascii_lowercase();
        let sound = ["opus", "mp3", "wav", "ogg", "flac", "m4a", "aac"].contains(&kind.as_str());
        // Имя файла человека в журнал не пишем: достаточно знать, что это не сигнал прошивки.
        sound.then(|| if path.starts_with("/system") { path.file_name()?.to_str().map(str::to_owned) } else { Some("свой файл".into()) })?
    })
}

/// Короткий журнал в оперативной памяти: по нему видно, что и куда ушло. Адресов и названий музыки в нём нет.
pub fn note(text: &str) {
    let path = std::env::var("BT_SPEAKERS_LOG").unwrap_or_else(|_| LOG.into());
    let full = fs::metadata(&path).is_ok_and(|m| m.len() > LOG_LIMIT);
    let file = fs::OpenOptions::new().create(true).write(true).append(!full).truncate(full).open(&path);
    if let Ok(mut file) = file {
        let _ = file.write_all(format!("{:.3} [{}] {text}\n", tee::unix_ms() as f64 / 1000.0, std::process::id()).as_bytes());
    }
}

/// Миллисекунды от начала часа: часовой пояс журнала тогда не важен.
fn in_hour(line: &str) -> Option<i64> {
    let time = line.split_once("] [")?.1.get(14..23)?;
    let (minute, second) = time.split_once(':')?;
    let (second, ms) = second.split_once('.')?;
    Some((minute.parse::<i64>().ok()? * 60 + second.parse::<i64>().ok()?) * 1000 + ms.parse::<i64>().ok()?)
}

/// Что зазвучало в момент `born` (мс от начала часа): вид проигрывателя и его метка.
fn started(log: &str, born: i64) -> impl Iterator<Item = (&str, &str)> {
    log.lines().filter(|l| l.contains(PLAYING)).filter_map(move |line| {
        const HOUR: i64 = 3_600_000;
        let after = (in_hour(line)? - born + HOUR + HOUR / 2) % HOUR - HOUR / 2;
        let (_, player) = line.split(PLAYING).next()?.rsplit_once('[')?;
        let (kind, rest) = player.split_once(' ')?;
        let mark = rest.split_once("mark=")?.1.split([' ', ']']).next()?;
        let fits = (-EARLY..LATE).contains(&after) && !mark.is_empty() && mark.bytes().all(|b| b.is_ascii_alphanumeric());
        fits.then_some((kind, mark))
    })
}

/// Когда Алиса открыла это устройство: с запуском оболочки, которая стала нами.
fn born() -> Option<i64> {
    let stat = fs::read_to_string("/proc/self/stat").ok()?;
    let ticks: f64 = stat.rsplit_once(')')?.1.split_whitespace().nth(19)?.parse().ok()?;
    let uptime: f64 = fs::read_to_string("/proc/uptime").ok()?.split_whitespace().next()?.parse().ok()?;
    let hertz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
    let age = ((uptime - ticks / hertz) * 1000.0) as i64;
    Some((tee::unix_ms() as i64 - age) % 3_600_000)
}

/// Спросить у журнала Алисы, что она включила. Голос и трек часто готовятся одновременно, поэтому каждую
/// запись забирает только один из нас.
fn ask_player() -> Option<String> {
    let marks = std::env::temp_dir().join("bt-speakers-marks");
    let _ = fs::create_dir_all(&marks);
    // Прошлые метки больше не встретятся.
    let old = |e: &fs::DirEntry| e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|age| age.as_secs() > 60));
    fs::read_dir(&marks).into_iter().flatten().flatten().filter(old).for_each(|e| {
        let _ = fs::remove_file(e.path());
    });
    let (born, since) = (born()?, Instant::now());
    while since.elapsed() < Duration::from_millis(LATE as u64) {
        let text = player_log();
        let ours = started(&text, born).find(|(_, mark)| fs::File::options().write(true).create_new(true).open(marks.join(mark)).is_ok());
        if let Some((kind, _)) = ours {
            return Some(kind.to_owned());
        }
        thread::sleep(Duration::from_millis(10));
    }
    None
}

/// Журнал проигрывателя: прошлый файл и текущий. Они маленькие, прошивка сменяет их через каждые 10 КБ.
pub fn player_log() -> String {
    let path = std::env::var("BT_SPEAKERS_PLAYER_LOG").unwrap_or_else(|_| PLAYER_LOG.into());
    [format!("{path}.1"), path].iter().map(|p| tail(p).unwrap_or_default()).collect()
}

fn tail(path: &str) -> io::Result<String> {
    let mut file = fs::File::open(path)?;
    let size = file.metadata()?.len();
    file.seek(io::SeekFrom::Start(size.saturating_sub(64 * 1024)))?;
    let mut raw = vec![];
    file.read_to_end(&mut raw)?;
    Ok(String::from_utf8_lossy(&raw).into_owned())
}

struct Stream<'a> {
    rate: &'a str,
    channels: &'a str,
    name: &'a str,
}

impl Stream<'_> {
    /// Динамик Станции.
    fn open(&self) -> io::Result<Child> {
        let mut command = Command::new(tee::aplay());
        command.args(["-q", "-D", STATION, "-t", "raw", "-r", self.rate, "-c", self.channels, "-f", self.name]);
        // Окружение Алисы нашим процессам не нужно: с её переменной мы снова попали бы сами в себя.
        command.env_clear().env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin");
        command.envs(std::env::vars().filter(|(key, _)| key.starts_with("BT_SPEAKERS_")));
        command.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
        tee::die_together(&mut command, libc::SIGINT);
        let child = command.spawn()?;
        if let Some(input) = &child.stdin {
            unsafe { libc::fcntl(input.as_raw_fd(), libc::F_SETPIPE_SZ, 8 * 1024) };
            tee::unblock(input);
        }
        Ok(child)
    }
}

/// Просьбы, которые расслышала Алиса. Она пишет их в свой журнал, прошивка сменяет его через каждые 100 КБ.
pub struct Phrases {
    path: String,
    file: u64,
    read: u64,
    /// Недописанная строка. Байты: чтение могло оборваться посреди буквы.
    rest: Vec<u8>,
}

impl Phrases {
    /// Сказанное раньше не читаем.
    pub fn new() -> Self {
        let path = std::env::var("BT_SPEAKERS_ALICE_LOG").unwrap_or_else(|_| "/data/quasar/daemons_logs/maind.log".into());
        let mut new = Self { path, file: 0, read: 0, rest: vec![] };
        new.skip();
        new
    }

    pub fn skip(&mut self) {
        let meta = fs::metadata(&self.path);
        (self.file, self.read) = meta.map_or((0, 0), |m| (m.ino(), m.len()));
        self.rest.clear();
    }

    pub fn next(&mut self) -> Vec<String> {
        let Ok(mut file) = fs::File::open(&self.path) else { return vec![] };
        let Ok(meta) = file.metadata() else { return vec![] };
        if meta.ino() != self.file || meta.len() < self.read {
            (self.file, self.read) = (meta.ino(), 0);
            self.rest.clear();
        }
        if meta.len() == self.read || file.seek(io::SeekFrom::Start(self.read)).is_err() {
            return vec![];
        }
        self.read += file.read_to_end(&mut self.rest).unwrap_or(0) as u64;
        let whole = self.rest.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        let lines: Vec<u8> = self.rest.drain(..whole).collect();
        let lines = String::from_utf8_lossy(&lines);
        let phrase = |line: &str| Some(line.split_once("onAliceStateChanged: BUSY, recognizedPhrase='")?.1.trim_end().strip_suffix('\'')?.to_owned());
        lines.lines().filter_map(phrase).collect()
    }
}

/// Поставить музыку Алисы на паузу. Просим её саму, через канал, по которому с ней говорит и ядро:
/// CANCEL_DIALOG_AND_CLEAR_QUEUE очищает её звуковую очередь, и «Алиса, продолжи» потом работает.
pub async fn pause() -> io::Result<()> {
    const CLEAR_QUEUE: u8 = 6;
    let field = |number: u8, body: &[u8]| [&[number << 3 | 2, body.len() as u8], body].concat();
    let remote = [field(7, b"AliceCapability"), field(8, &[1 << 3, CLEAR_QUEUE])].concat();
    // Поля 252 и 253 конверта: сам вызов и его вид, 210.
    let message = [&[0xe2, 0x0f, remote.len() as u8], remote.as_slice(), &[0xe8, 0x0f, 0xd2, 0x01]].concat();
    let address = std::env::var("BT_SPEAKERS_QUASAR").unwrap_or_else(|_| "127.0.0.1:9875".into());
    tokio::task::spawn_blocking(move || {
        let address = address.parse().map_err(|_| io::ErrorKind::InvalidInput)?;
        let mut stream = std::net::TcpStream::connect_timeout(&address, Duration::from_millis(400))?;
        stream.set_write_timeout(Some(Duration::from_millis(400)))?;
        stream.write_all(&[&(message.len() as u32).to_le_bytes(), message.as_slice()].concat())?;
        // Оборванное сразу соединение она может не успеть прочитать.
        thread::sleep(Duration::from_millis(50));
        Ok(())
    })
    .await?
}

/// Запустить держателя колонки. Без плагина он не живёт.
pub fn hub() -> io::Result<Child> {
    let mut command = Command::new(std::env::current_exe()?);
    command.arg("hub").stdin(Stdio::null()).stdout(Stdio::null());
    tee::die_together(&mut command, libc::SIGKILL);
    command.spawn()
}

/// Дать доиграть остаток. Возвращает, закончилось ли всё хорошо.
fn close(mut child: Child) -> bool {
    drop(child.stdin.take());
    let since = Instant::now();
    while since.elapsed() < TAIL {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => thread::sleep(Duration::from_millis(10)),
            Err(_) => return false,
        }
    }
    tee::release(&mut child);
    false
}

/// Есть ли звук. `false` — за это время ничего не пришло.
fn wait(fd: i32, time: Duration) -> bool {
    let mut poll = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    unsafe { libc::poll(&mut poll, 1, time.as_millis() as i32) != 0 }
}

/// `alice <маршрут> <частота> <каналы> <формат>`
pub fn run(args: &[String]) {
    let parent = std::os::unix::process::parent_id();
    let file = sound_file(parent);
    // От Алисы достались её файлы и соединения.
    (3..1024).for_each(|fd| unsafe {
        libc::close(fd);
    });
    // Без буфера: оставшееся в нём `poll` не увидел бы, и хвост звука застрял бы до следующего.
    let mut input = ManuallyDrop::new(unsafe { fs::File::from_raw_fd(0) });
    let [route, rate, channels, name] = args else {
        let _ = io::copy(&mut *input, &mut io::sink());
        return;
    };
    // Больше держать нельзя: на столько же опоздают «пауза» и «стоп».
    unsafe { libc::fcntl(input.as_raw_fd(), libc::F_SETPIPE_SZ, 16 * 1024) };
    let format = Format::read(rate, channels, name);
    let (music, why) = if !plays_music(parent) {
        (false, "не музыкальный процесс".to_owned())
    } else if let Some(file) = &file {
        (false, format!("звуковой файл: {file}"))
    } else if [rate, channels, name] != [hub::RATE, hub::CHANNELS, hub::FORMAT] {
        (false, "не похоже на музыку".into())
    } else {
        match ask_player().as_deref() {
            Some("audio") => (true, "музыка".into()),
            Some(other) => (false, other.to_owned()),
            None => (false, "в журнале Алисы не нашлось".into()),
        }
    };
    note(&format!("{name} {rate} Гц, каналов {channels}: {why} → {}", if music { "колонка" } else { "Станция" }));
    if music {
        if hub::play(Path::new(route)) {
            return note("трек закончился");
        }
        note("колонка не приняла музыку → Станция");
    }

    let stream = Stream { rate, channels, name };
    // Открываем сразу, чтобы речь не опаздывала.
    let mut child = stream.open().ok();
    let mut buf = vec![0; 4 * 1024];
    let (mut total, mut failures, begun) = (Duration::ZERO, 0u32, Instant::now());
    loop {
        if child.is_some() && !wait(input.as_raw_fd(), IDLE) {
            child.take().map(close);
            // Алиса поставила музыку на паузу: теперь колонку можно занять, и дальше трек пойдёт на неё.
            if music && hub::play(Path::new(route)) {
                return note("трек закончился");
            }
            continue;
        }
        let n = match input.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        let time = format.as_ref().map_or(Duration::ZERO, |f| f.time(n));
        total += time;
        if child.is_none() && failures < 3 {
            child = stream.open().ok();
        }
        let sent = child.as_mut().and_then(|c| c.stdin.as_mut()).is_some_and(|pipe| tee::write_within(pipe, &buf[..n], tee::HUNG).is_ok());
        if !sent {
            // Динамик отказал. Если не выйдет и заново, читаем вхолостую.
            if failures < 3 {
                failures += 1;
                note("динамик не открылся или завис, открываю заново");
            }
            if let Some(mut dead) = child.take() {
                tee::release(&mut dead);
            }
            thread::sleep(time);
        }
    }
    let clean = child.take().is_none_or(close);
    note(&format!("конец: звука {:.1} с, прошло {:.1} с{}", total.as_secs_f64(), begun.elapsed().as_secs_f64(), if clean { "" } else { ", с ошибкой" }));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(list: &str) -> Vec<(String, String)> {
        list.split(' ').map(|v| v.split_once('=').unwrap()).map(|(k, v)| (k.into(), v.into())).collect()
    }

    fn found(alice: &[(String, String)], jarvis: &[(String, String)]) -> Option<String> {
        choose(alice, jarvis).map(|m| format!("{}={}", m.key, m.value))
    }

    #[test]
    fn tells_alice_from_jarvis() {
        // Как на Станции Мини 2: `mediad`, другой процесс прошивки и ядро.
        let mediad = env("CA_CERTIFICATES=/system/ca-certificates.crt LD_LIBRARY_PATH=:/system/vendor/quasar/libs MALLOC_ARENA_MAX=2 PWD=.");
        let whole = env("GST_PLUGIN_PATH=/system/vendor/quasar/libs HOME=/ LD_LIBRARY_PATH=/libs OLDPWD=/system/vendor/quasar SHLVL=4 TERM=linux");
        let jarvis = env("HOME=/ PATH=/sbin:/bin PWD=/ SHLVL=4 TERM=linux");
        assert_eq!(found(&mediad, &jarvis).as_deref(), Some("MALLOC_ARENA_MAX=2"));
        assert_eq!(found(&whole, &jarvis).as_deref(), Some("GST_PLUGIN_PATH=/system/vendor/quasar/libs"));
        // Общая с Джарвисом переменная ничего не говорит.
        assert_eq!(found(&mediad, &env("MALLOC_ARENA_MAX=1")), None);
        assert_eq!(found(&env("LD_PRELOAD=/a A=b:c"), &jarvis), None);
    }

    #[test]
    fn hears_what_alice_was_told() {
        let path = std::env::temp_dir().join(format!("bt-phrases-{}", std::process::id()));
        let line = |state: &str, phrase: &str| format!("[7:8] [2026-12-27 14:44:47.044] [sdk] [info] [alice_state_machine.cpp:414] onAliceStateChanged: {state}, recognizedPhrase='{phrase}'\n");
        fs::write(&path, line("BUSY", "сказано раньше")).unwrap();
        let size = fs::metadata(&path).unwrap();
        let mut phrases = Phrases { path: path.display().to_string(), file: size.ino(), read: size.len(), rest: vec![] };
        assert!(phrases.next().is_empty());
        let mut file = fs::File::options().append(true).open(&path).unwrap();
        let text = line("LISTENING", "не до конца") + &line("BUSY", "Режим Яндекс");
        let (head, tail) = text.as_bytes().split_at(text.len() - 9);
        file.write_all(head).unwrap();
        assert!(phrases.next().is_empty(), "строка ещё не дописана");
        file.write_all(tail).unwrap();
        assert_eq!(phrases.next(), ["Режим Яндекс"]);
        // Журнал сменился.
        fs::rename(&path, path.with_extension("1")).unwrap();
        fs::write(&path, line("BUSY", "Дальше")).unwrap();
        assert_eq!(phrases.next(), ["Дальше"]);
        assert!(phrases.next().is_empty());
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("1"));
    }

    #[test]
    fn tells_voice_from_music() {
        // Настоящие записи с Мини 2: ответ и трек готовились почти одновременно.
        let log = "\
[2444:16575] [2026-12-27 13:26:55.995] [media] [info] [gstreamer_audio_player2.cpp:1170] [voice mark=Nj4EAH live] State changed from GST_STATE_NULL to GST_STATE_READY (pending GST_STATE_PAUSED)
[2444:16575] [2026-12-27 13:26:56.078] [media] [info] [gstreamer_audio_player2.cpp:1170] [voice mark=Nj4EAH live] State changed from GST_STATE_READY to GST_STATE_PAUSED
[2444:16578] [2026-12-27 13:26:56.221] [media] [info] [gstreamer_audio_player2.cpp:1170] [audio stream=2214982 mark=Uk3T2O] State changed from GST_STATE_READY to GST_STATE_PAUSED
[2444:16578] [2026-12-27 13:26:59.126] [media] [info] [gstreamer_audio_player2.cpp:1170] [audio stream=2214982 mark=Uk3T2O] State changed from GST_STATE_PLAYING to GST_STATE_PAUSED";
        let at = |second: i64, ms: i64| (26 * 60 + second) * 1000 + ms;
        assert_eq!(started(log, at(56, 50)).collect::<Vec<_>>(), [("voice", "Nj4EAH"), ("audio", "Uk3T2O")]);
        assert_eq!(started(log, at(56, 190)).collect::<Vec<_>>(), [("audio", "Uk3T2O")]);
        assert_eq!(started(log, at(58, 0)).next(), None);
        // Переход через начало часа.
        let line = log.lines().nth(2).unwrap().replace("13:26:56.221", "14:00:00.010");
        assert_eq!(started(&line, 3_599_980).next(), Some(("audio", "Uk3T2O")));
    }
}
