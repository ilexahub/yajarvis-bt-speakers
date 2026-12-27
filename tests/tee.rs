// SPDX-License-Identifier: GPL-3.0-or-later

//! Раздача звука на несколько колонок: настоящий процесс `tee` и модели звуковых устройств,
//! которые записывают, в какой момент прозвучал каждый кадр.
#![cfg(target_os = "linux")]

use serde_json::json;
use std::{
    fs,
    io::{Read, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Mutex, MutexGuard},
    thread::{self, sleep},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const RATE: u64 = 48_000;
const MAIN: &str = "AA:BB:CC:DD:EE:01";
const SECOND: &str = "AA:BB:CC:DD:EE:02";

fn now_us() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_micros() as i64
}
fn at(us: i64) {
    let left = us - now_us();
    if left > 0 {
        sleep(Duration::from_micros(left as u64));
    }
}

/// Не тест: под этим именем `tee` запускает «aplay». Открывается не сразу, начинает играть с запаса `-R`,
/// играет в реальном времени и останавливается, если звук кончился. Файл `gone_<имя>` — колонка отключилась,
/// `stuck_<имя>` — связь пропала, но Bluetooth об этом ещё не знает и просто не принимает звук,
/// `slow_<имя>` — открывается целую секунду, как только что подключённая.
#[test]
#[ignore]
fn fake_aplay() {
    let Ok(args) = std::env::var("FAKE_ARGS") else { return };
    let args: Vec<&str> = args.split(' ').collect();
    let find = |key: &str| args.iter().position(|a| *a == key).map(|i| args[i + 1]);
    let value = |key: &str| find(key).unwrap();
    let name = value("-D").trim_start_matches("bluealsa_direct:DEV=").trim_end_matches(",PROFILE=a2dp").replace(':', "");
    let primed: i64 = find("-R").map_or(100_000, |v| v.parse().unwrap());
    sleep(Duration::from_millis(90));
    let dir = std::env::var("FAKE_LOG").unwrap();
    let is = |state: &str| Path::new(&format!("{dir}/{state}_{name}")).exists();
    if is("gone") {
        std::process::exit(1);
    }
    // BlueALSA пускает на колонку только один поток.
    let lock = fs::File::create(format!("{dir}/lock_{name}")).unwrap();
    if name != "default" && unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&lock), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        std::process::exit(1);
    }
    if is("slow") {
        sleep(Duration::from_millis(1000));
    }
    fs::write(format!("{dir}/pid_{name}"), std::process::id().to_string()).unwrap();
    if ["MALLOC_ARENA_MAX", "LD_PRELOAD", "LD_LIBRARY_PATH"].iter().any(|key| std::env::var_os(key).is_some()) {
        fs::write(format!("{dir}/dirty"), "").unwrap();
    }
    // Смеситель динамика Станции общий: кто его занял, обязан отсоединиться сам, по SIGINT или с концом звука.
    let attached = format!("{dir}/attached_{}", std::process::id());
    if name == "default" {
        extern "C" fn detach(_: libc::c_int) {
            unsafe {
                libc::unlink(ATTACHED.load(std::sync::atomic::Ordering::Relaxed));
                libc::_exit(1);
            }
        }
        let path = std::ffi::CString::new(attached.clone()).unwrap().into_raw();
        ATTACHED.store(path, std::sync::atomic::Ordering::Relaxed);
        fs::write(&attached, "").unwrap();
        for signal in [libc::SIGINT, libc::SIGTERM] {
            unsafe { libc::signal(signal, detach as *const () as libc::sighandler_t) };
        }
        // Смеситель испорчен: первый, кто открыл динамик, висит, пока его не попросят уйти.
        if fs::remove_file(format!("{dir}/hung_{name}")).is_ok() {
            loop {
                sleep(Duration::from_secs(1));
            }
        }
    }
    let mut log = fs::OpenOptions::new().append(true).create(true).open(format!("{dir}/{name}")).unwrap();
    let mut waiting: Vec<u32> = vec![];
    let mut tail: Option<i64> = None;
    let mut chunk = vec![0; 960 * 2 * value("-c").parse::<usize>().unwrap()];
    let mut input = std::io::stdin().lock();
    while input.read_exact(&mut chunk).is_ok() {
        if is("gone") {
            std::process::exit(1);
        }
        while is("stuck") {
            sleep(Duration::from_millis(20));
        }
        let tag = u32::from_le_bytes(chunk[..4].try_into().unwrap());
        if tail.is_some_and(|t| t < now_us()) {
            tail = None;
        }
        waiting.push(tag);
        if tail.is_none() && waiting.len() as i64 * 20_000 >= primed {
            tail = Some(now_us());
        }
        if let Some(t) = &mut tail {
            for tag in waiting.drain(..) {
                writeln!(log, "{t} {tag}").unwrap();
                *t += 20_000;
            }
            at(*t - 240_000);
        }
    }
    // Звук кончился: `aplay` сначала доигрывает то, что уже принял.
    at(tail.unwrap_or(now_us() + 50_000));
    let _ = fs::remove_file(attached);
}
static ATTACHED: std::sync::atomic::AtomicPtr<libc::c_char> = std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

/// Обработчики сигналов общие на весь процесс, поэтому тесты идут по одному.
static ONE: Mutex<()> = Mutex::new(());

struct Lab {
    dir: PathBuf,
    _one: MutexGuard<'static, ()>,
}

impl Lab {
    fn new(name: &str) -> Self {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("bt-tee-{}-{name}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let test = std::env::current_exe().unwrap();
        let script = format!(
            "#!/bin/sh\nFAKE_ARGS=\"$*\" FAKE_LOG={} exec {} --exact fake_aplay --ignored --nocapture >/dev/null\n",
            dir.display(),
            test.display()
        );
        fs::write(dir.join("aplay"), script).unwrap();
        fs::set_permissions(dir.join("aplay"), fs::Permissions::from_mode(0o755)).unwrap();
        Self { dir, _one }
    }
    fn route(&self, outputs: &[(&str, u64)]) {
        self.route_settling(outputs, 0);
    }
    /// `settled` — когда колонки проснутся после подключения, мс Unix-времени.
    fn route_settling(&self, outputs: &[(&str, u64)], settled: i64) {
        let settled: std::collections::HashMap<_, _> = outputs.iter().map(|(device, _)| (*device, settled)).collect();
        let outputs: Vec<_> = outputs.iter().map(|(device, delay)| json!({"device": device, "delay": delay})).collect();
        fs::write(self.dir.join("tmp"), json!({"lag": 200, "pid": std::process::id(), "outputs": outputs, "settled": settled}).to_string()).unwrap();
        fs::rename(self.dir.join("tmp"), self.dir.join("outputs.json")).unwrap();
    }
    fn tee(&self, profile: &str) -> Child {
        let bin = std::env::var("BT_SPEAKERS_BIN").unwrap_or(env!("CARGO_BIN_EXE_bt-speakers").into());
        let route = self.dir.join("outputs.json");
        let args = ["tee", route.to_str().unwrap(), MAIN, profile, "48000", "2", "S16_LE"];
        Command::new(bin).args(args).env("BT_SPEAKERS_APLAY", self.dir.join("aplay")).env("BT_SPEAKERS_REF", self.dir.join("ref")).stdin(Stdio::piped()).spawn().unwrap()
    }
    fn set(&self, state: &str, device: &str) {
        fs::write(self.dir.join(format!("{state}_{}", device.replace(':', ""))), "").unwrap();
    }
    /// Когда прозвучали кадры: (время, номер кадра). Тишина не считается.
    fn heard(&self, device: &str) -> Vec<(i64, i64)> {
        let text = fs::read_to_string(self.dir.join(device.replace(':', ""))).unwrap_or_default();
        text.lines()
            // Процесс, остановленный на полуслове, мог не дописать строку.
            .filter_map(|l| l.split_once(' ').filter(|(t, _)| t.len() == 16))
            .filter_map(|(t, tag)| Some((t.parse().ok()?, tag.parse::<i64>().ok()?)))
            .filter(|(_, tag)| *tag > 0)
            .collect()
    }
}
impl Drop for Lab {
    fn drop(&mut self) {
        // Ни один проигрыватель динамика не убит: каждый отсоединился сам.
        let left = || fs::read_dir(&self.dir).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("attached_")).count();
        for _ in 0..100 {
            if left() == 0 {
                break;
            }
            sleep(Duration::from_millis(10));
        }
        if !thread::panicking() {
            assert_eq!(left(), 0, "проигрыватель динамика Станции убит");
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Музыка ядра после ALSA: порции по 125 мс точно в темпе игры, без запаса.
fn feed(input: &mut impl Write, first: u32, ms: i64) {
    let begin = now_us();
    for k in 0..ms / 125 {
        at(begin + k * 125_000);
        input.write_all(&frames(first + k as u32 * 6000, 6000)).unwrap();
    }
}

fn frames(first: u32, count: u32) -> Vec<u8> {
    (first..first + count).flat_map(|n| (n + 1).to_le_bytes()).collect()
}

/// Все порции с кадрами из `range` прозвучали в срок. Возвращает время кадра 0 на этом устройстве.
fn timeline(name: &str, heard: &[(i64, i64)], range: std::ops::Range<i64>) -> i64 {
    let mine: Vec<_> = heard.iter().filter(|(_, tag)| range.contains(tag)).map(|(t, tag)| t - (tag - 1) * 1_000_000 / RATE as i64).collect();
    assert!(mine.len() as i64 >= (range.end - range.start) / 960 - 8, "{name}: кадры {range:?}: только {} порций", mine.len());
    let (min, max) = (mine.iter().min().unwrap(), mine.iter().max().unwrap());
    assert!(max - min < 12_000, "{name}: кадры {range:?} гуляют на {} мс", (max - min) / 1000);
    (min + max) / 2
}

/// Насколько устройства расходятся с тем, что задано, мс.
fn together(lab: &Lab, want: &[(&str, i64)], range: std::ops::Range<i64>) -> i64 {
    let zero: Vec<i64> = want.iter().map(|(d, delay)| timeline(d, &lab.heard(d), range.clone()) - delay * 1000).collect();
    let apart = zero.iter().max().unwrap() - zero.iter().min().unwrap();
    eprintln!("кадры {range:?}: колонки расходятся на {:.1} мс", apart as f64 / 1000.0);
    assert!(apart <= 12_000, "колонки расходятся на {:.1} мс", apart as f64 / 1000.0);
    *zero.iter().min().unwrap()
}

#[test]
fn speakers_play_together() {
    let lab = Lab::new("music");
    lab.route(&[(MAIN, 0), (SECOND, 0), ("default", 200)]);
    let mut tee = lab.tee("a2dp");
    let mut input = tee.stdin.take().unwrap();

    // Две секунды музыки, затем сеть «подвисла», и музыка пошла снова.
    let begin = now_us();
    feed(&mut input, 0, 2000);
    sleep(Duration::from_millis(1500));
    feed(&mut input, 200_000, 2000);
    drop(input);
    let closed = now_us();
    assert!(tee.wait().unwrap().success());
    let finished = now_us();

    let all = [(MAIN, 0), (SECOND, 0), ("default", 200)];
    let zero = together(&lab, &all, 1..96_000);
    assert!((zero - begin) < 400_000, "первый звук через {} мс", (zero - begin) / 1000);
    let zero = together(&lab, &all, 200_000..296_000);
    // Процесс живёт ровно до конца звука: по нему ядро узнаёт, что пора слушать или включать следующий трек.
    let end = zero + 296_000 * 1_000_000 / RATE as i64 + 200_000;
    assert!((finished - end).abs() < 80_000, "закончил на {} мс позже звука", (finished - end) / 1000);
    assert!(finished - closed < 900_000);
}

#[test]
fn mode_and_delay_change_during_music() {
    let lab = Lab::new("change");
    lab.route(&[(MAIN, 50), ("default", 250)]);
    let mut tee = lab.tee("a2dp");
    let mut input = tee.stdin.take().unwrap();
    let route = lab.dir.join("outputs.json");
    std::thread::scope(|s| {
        s.spawn(|| feed(&mut input, 0, 6000));
        sleep(Duration::from_millis(1800));
        lab.route(&[(MAIN, 50), ("default", 150), (SECOND, 50)]);
        sleep(Duration::from_millis(2000));
        fs::remove_file(&route).unwrap();
    });
    drop(input);
    tee.wait().unwrap();
    together(&lab, &[(MAIN, 0), ("default", 200)], 1..60_000);
    together(&lab, &[(MAIN, 0), ("default", 100), (SECOND, 0)], 115_000..160_000);
    // Режим выключили: остальные замолчали, а колонка, которую выбрало ядро, доиграла до конца.
    assert!(lab.heard("default").last().unwrap().1 < 220_000 && lab.heard(SECOND).last().unwrap().1 < 220_000);
    timeline(MAIN, &lab.heard(MAIN), 1..288_000);
}

/// Колонку только что подключили, и она открывается секунду. Ответ звучит позже, но с первого слова.
#[test]
fn slow_speaker_does_not_lose_the_beginning() {
    let lab = Lab::new("slow");
    lab.set("slow", MAIN);
    let mut tee = lab.tee("a2dp");
    let mut input = tee.stdin.take().unwrap();
    // Ответ пришёл весь сразу, и он длиннее, чем мы храним.
    input.write_all(&frames(0, 6 * 48_000)).unwrap();
    drop(input);
    assert!(tee.wait().unwrap().success());
    let heard = lab.heard(MAIN);
    eprintln!("колонка сыграла кадры {}…{}", heard[0].1, heard.last().unwrap().1);
    assert!(heard[0].1 <= 960, "пропало {} мс начала", heard[0].1 / 48);
    timeline(MAIN, &heard, 1..6 * 48_000);
    assert!(lab.heard("default").is_empty(), "Станция вмешалась зря");
}

/// Только что подключённая колонка несколько секунд принимает звук, но молчит (замер на Ginzzu-204).
/// Это время с ней вместе играет Станция, и ни слова не пропадает.
#[test]
fn station_covers_a_waking_speaker() {
    let lab = Lab::new("waking");
    // Плагин ещё не видел колонку: ядро заметило её раньше.
    lab.route(&[]);
    let mut tee = lab.tee("a2dp");
    let begin = now_us();
    let mut input = tee.stdin.take().unwrap();
    std::thread::scope(|s| {
        s.spawn(|| feed(&mut input, 0, 5000));
        sleep(Duration::from_millis(700));
        lab.route_settling(&[(MAIN, 0)], begin / 1000 + 2500);
    });
    drop(input);
    assert!(tee.wait().unwrap().success());
    let station = lab.heard("default");
    let (first, last) = (station.first().expect("Станция молчит, начало пропало"), station.last().unwrap());
    eprintln!("Станция играла кадры {}…{}, замолчала через {} мс после подключения", first.1, last.1, (last.0 - begin) / 1000);
    assert!(first.1 <= 960);
    assert!((2300..3000).contains(&((last.0 - begin) / 1000)));
    // Обе звучат в одно и то же время с учётом запаздывания Bluetooth: перехода не слышно.
    together(&lab, &[(MAIN, 0), ("default", 200)], 1..48_000);
    timeline(MAIN, &lab.heard(MAIN), 1..5 * 48_000);

    // Плагин выключен: узнать, давно ли подключена колонка, не у кого, и Станция не вмешивается.
    fs::remove_file(lab.dir.join("outputs.json")).unwrap();
    let mut tee = lab.tee("a2dp");
    tee.stdin.take().unwrap().write_all(&frames(500_000, 48_000)).unwrap();
    tee.wait().unwrap();
    assert!(lab.heard("default").iter().all(|(_, tag)| *tag < 500_000), "Станция вмешалась зря");
}

/// Колонка занята музыкой (ядро 0.11.7 открывает для ответа второй поток). Ответ целиком произносит Станция,
/// а эхоподавление не получает звук, которого на колонке не было.
#[test]
fn busy_speaker_hands_the_answer_to_the_station() {
    let lab = Lab::new("busy");
    lab.set("gone", MAIN);
    let socket = std::os::unix::net::UnixDatagram::bind(lab.dir.join("ref")).unwrap();
    socket.set_nonblocking(true).unwrap();

    let mut tee = lab.tee("a2dp");
    let begin = now_us();
    let mut input = tee.stdin.take().unwrap();
    input.write_all(&frames(0, 3 * 48_000)).unwrap();
    drop(input);
    assert!(tee.wait().unwrap().success());
    let heard = lab.heard("default");
    let first = heard.first().expect("ответа не слышно нигде");
    eprintln!("Станция начала через {} мс с кадра {}", (first.0 - begin) / 1000, first.1);
    assert!(first.1 <= 960, "пропало {} мс начала", first.1 / 48);
    assert!(first.0 - begin < 1_500_000);
    timeline("default", &heard, 1..3 * 48_000);

    // Щелчок через секунду после нажатия никому не нужен: молча пропускаем и не задерживаем ядро.
    let mut tee = lab.tee("a2dp");
    let begin = now_us();
    let mut input = tee.stdin.take().unwrap();
    input.write_all(&frames(500_000, 9_600)).unwrap();
    drop(input);
    tee.wait().unwrap();
    let took = (now_us() - begin) / 1000;
    assert!(took < 700, "щелчок задержал ядро на {took} мс");
    assert!(lab.heard("default").iter().all(|(_, tag)| *tag < 500_000));

    let mut buf = [0; 8192];
    assert!(socket.recv(&mut buf).is_err(), "опорный звук ушёл, хотя колонка молчала");
}

/// Новое ядро складывает музыку, голос и щелчки в один поток: порции по 20 мс в темпе игры,
/// между звуками тишина. Для нас это один непрерывный отрезок.
#[test]
fn one_long_stream_with_pauses_stays_whole() {
    let lab = Lab::new("mixed");
    lab.route(&[(MAIN, 0), ("default", 200)]);
    let mut tee = lab.tee("a2dp");
    let mut input = tee.stdin.take().unwrap();
    let begin = now_us();
    for k in 0..300u32 {
        // Ядро присылает порцию не точно в срок, а с разбросом до 80 мс.
        at(begin + i64::from(k) * 20_000 + i64::from(k * 7919 % 80) * 1000);
        let sound = !(100..200).contains(&k);
        let data = if sound { frames(k * 960, 960) } else { vec![0; 960 * 4] };
        input.write_all(&data).unwrap();
    }
    drop(input);
    assert!(tee.wait().unwrap().success());
    for device in [MAIN, "default"] {
        let heard = lab.heard(device);
        let zero = |range: std::ops::Range<i64>| timeline(device, &heard, range);
        let (before, after) = (zero(1..96_000), zero(192_001..288_000));
        assert!((before - after).abs() < 8_000, "{device}: после паузы звук сдвинулся на {} мс", (after - before) / 1000);
    }
    together(&lab, &[(MAIN, 0), ("default", 200)], 1..96_000);
}

/// Эхоподавление Станции получает звук внешней колонки чуть раньше, чем его услышит микрофон.
#[test]
fn echo_canceller_gets_the_speaker_sound() {
    let lab = Lab::new("echo");
    let socket = std::os::unix::net::UnixDatagram::bind(lab.dir.join("ref")).unwrap();
    socket.set_read_timeout(Some(Duration::from_millis(1500))).unwrap();
    // Приёмник jarvis-vqe: очередь, из которой звук забирают в темпе игры. Пусто — подставляется тишина.
    let receiver = std::thread::spawn(move || {
        let (mut heard, mut tail, mut gaps, mut buf) = (vec![], 0i64, 0, vec![0; 8192]);
        while let Ok(n) = socket.recv(&mut buf) {
            let now = now_us();
            if now > tail {
                gaps += 1;
                tail = now;
            }
            let samples: Vec<i64> = buf[..n].chunks_exact(2).map(|s| i64::from(i16::from_le_bytes([s[0], s[1]]))).collect();
            heard.push((tail, samples[0]));
            tail += samples.len() as i64 * 1_000_000 / RATE as i64;
        }
        (heard, gaps)
    });
    // Каждую миллисекунду громкость на единицу больше: по ней видно, какое место музыки звучит.
    let ramp = |ms: std::ops::Range<i16>| -> Vec<u8> {
        ms.flat_map(|v| std::iter::repeat_n([v + 1, v + 1], 48)).flatten().flat_map(i16::to_le_bytes).collect()
    };
    lab.route(&[(MAIN, 0)]);
    let mut tee = lab.tee("a2dp");
    let mut input = tee.stdin.take().unwrap();
    input.write_all(&ramp(0..3000)).unwrap();
    // Когда играет и сама Станция, её звук ядро слышит без нас.
    lab.route(&[(MAIN, 0), ("default", 200)]);
    input.write_all(&ramp(3000..5000)).unwrap();
    drop(input);
    tee.wait().unwrap();

    let (sent, gaps) = receiver.join().unwrap();
    assert_eq!(gaps, 1, "в опорном звуке разрывы");
    let zero = |list: &[(i64, i64)]| {
        let mut v: Vec<i64> = list.iter().map(|(t, ms)| t - ms * 1000).collect();
        v.sort();
        (v[v.len() / 2], v[v.len() - 1] - v[0])
    };
    let speaker: Vec<_> = lab.heard(MAIN).into_iter().map(|(t, tag)| (t, tag & 0xffff)).collect();
    let ((played, _), (reference, wander)) = (zero(&speaker), zero(&sent));
    // Колонка отстаёт на 200 мс, опорный звук опережает её эхо на 60.
    let early = 200 - (reference - played) / 1000;
    let last = sent.last().unwrap().1;
    eprintln!("опорный звук раньше эха на {early} мс, гуляет на {} мс, отправлен до {last} мс", wander / 1000);
    assert!((40..=80).contains(&early));
    assert!(wander < 5_000);
    assert!((2000..4000).contains(&last), "Станция играет сама, а опорный звук всё идёт");
}

/// Колонку отключили, она разрядилась или ушла из зоны: музыка переходит на Станцию, а потом обратно.
#[test]
fn station_takes_over_a_lost_speaker() {
    for state in ["gone", "stuck"] {
        let lab = Lab::new(state);
        let mut tee = lab.tee("a2dp");
        let mut input = tee.stdin.take().unwrap();
        let flag = lab.dir.join(format!("{state}_{}", MAIN.replace(':', "")));
        std::thread::scope(|s| {
            s.spawn(|| feed(&mut input, 0, 9000));
            sleep(Duration::from_millis(2000));
            fs::write(&flag, "").unwrap();
            sleep(Duration::from_millis(3000));
            fs::remove_file(&flag).unwrap();
        });
        drop(input);
        assert!(tee.wait().unwrap().success(), "{state}: музыка оборвалась");

        let (speaker, station) = (lab.heard(MAIN), lab.heard("default"));
        let (first, last) = (station.first().expect("Станция молчит").1 / 48, station.last().unwrap().1 / 48);
        let back = speaker.iter().map(|(_, tag)| tag / 48).find(|ms| *ms > 3500).expect("колонка не вернулась");
        eprintln!("{state}: Станция играла с {first} до {last} мс, колонка вернулась на {back} мс");
        // Колонка пропала на второй секунде музыки: пауза меньше секунды с небольшим.
        assert!((1500..3000).contains(&first), "Станция вступила на {first} мс");
        // Пока колонка молчит, Станция не прерывается, потом уступает ей.
        assert!(last > back && last < back + 2500, "Станция играла до {last}, колонка вернулась на {back} мс");
        timeline("Станция", &station, first * 48 + 1..last * 48);
        // Музыка не началась сначала и не отстала: время кадров на обоих устройствах одно.
        together(&lab, &[(MAIN, 0), ("default", 0)], back * 48 + 5_000..back * 48 + 30_000);
        assert!(speaker.last().unwrap().1 > 9000 * 48 - 3_000);
    }
}

#[test]
fn voice_comes_at_once_and_stops_at_once() {
    extern "C" fn handler(_: libc::c_int) {}
    let both = [libc::SIGINT, libc::SIGTERM];
    let lab = Lab::new("voice");
    lab.route(&[(SECOND, 0)]);

    // Короткий сигнал и ответ, который пришёл весь сразу: темп задаём мы.
    for (first, count) in [(0, 12_000), (100_000, 144_000)] {
        let mut tee = lab.tee("a2dp");
        let begin = now_us();
        let mut input = tee.stdin.take().unwrap();
        input.write_all(&frames(first, count)).unwrap();
        drop(input);
        tee.wait().unwrap();
        let took = (now_us() - begin) / 1000 - i64::from(count) / 48;
        assert!((100..500).contains(&took), "лишние {took} мс");
        together(&lab, &[(MAIN, 0), (SECOND, 0)], i64::from(first) + 1..i64::from(first + count));
    }

    // «Стоп»: aplay снимает обработчик сигнала и закрывает канал. Договаривать нельзя.
    both.iter().for_each(|s| unsafe { _ = libc::signal(*s, handler as *const () as libc::sighandler_t) });
    let mut tee = lab.tee("a2dp");
    let mut input = tee.stdin.take().unwrap();
    let writer = std::thread::spawn(move || input.write_all(&frames(500_000, 480_000)));
    sleep(Duration::from_millis(1500));
    unsafe { libc::signal(libc::SIGINT, libc::SIG_DFL) };
    let stopped = now_us();
    tee.wait().unwrap();
    let took = (now_us() - stopped) / 1000;
    both.iter().for_each(|s| unsafe { _ = libc::signal(*s, libc::SIG_DFL) });
    assert!(took < 100, "замолчал через {took} мс");
    assert!(writer.join().unwrap().is_err());

    // Звук микрофона гарнитуры никуда не раздаём.
    let data = frames(0, 12_000);
    let mut tee = lab.tee("sco");
    let before = lab.heard(SECOND).len();
    tee.stdin.take().unwrap().write_all(&data).unwrap();
    assert!(tee.wait().unwrap().success());
    assert_eq!(lab.heard(SECOND).len(), before);
    assert!(Path::new(&lab.dir).exists());
}

impl Lab {
    fn bin() -> String {
        std::env::var("BT_SPEAKERS_BIN").unwrap_or(env!("CARGO_BIN_EXE_bt-speakers").into())
    }
    /// Настройки, которые на Станции берутся из прошивки.
    fn env<'a>(&self, command: &'a mut Command) -> &'a mut Command {
        let file = |name: &str| self.dir.join(name);
        command.env("BT_SPEAKERS_APLAY", file("aplay")).env("BT_SPEAKERS_REF", file("ref")).env("BT_SPEAKERS_LOG", file("log"));
        command.env("BT_SPEAKERS_PLAYER_LOG", file("mediad.log")).env("TMPDIR", &self.dir)
    }
    /// Запись в журнале проигрывателя Алисы.
    fn player(&self, line: &str) {
        let ms = now_us() / 1000;
        let time = format!("{:02}:{:02}:{:02}.{:03}", ms / 3_600_000 % 24, ms / 60_000 % 60, ms / 1000 % 60, ms % 1000);
        let line = format!("[1:2] [2026-12-27 {time}] [media] [info] [player.cpp:1] {line}\n");
        fs::OpenOptions::new().append(true).create(true).open(self.dir.join("mediad.log")).unwrap().write_all(line.as_bytes()).unwrap();
    }
    fn hub(&self) -> Hub {
        let mut command = Command::new(Self::bin());
        command.env("BT_SPEAKERS_HOLD_MS", "6000");
        let child = self.env(command.arg("hub").current_dir(&self.dir)).spawn().unwrap();
        while !self.dir.join("alice.sock").exists() {
            sleep(Duration::from_millis(5));
        }
        Hub(child)
    }
    /// Процесс Алисы, который открыл устройство: оболочка с её аргументом и переменной, как после `popen` в ALSA.
    /// `kind` — что об этом звуке запишет в журнал её проигрыватель.
    fn alice(&self, arg: &str, kind: &str, sound: &str) -> Child {
        let script = format!(
            "[ -z '{sound}' ] || exec 5<'{sound}'; {} alice {} 48000 2 S16_LE; exit $?",
            Self::bin(),
            self.dir.join("outputs.json").display()
        );
        let mut command = Command::new("/bin/sh");
        command.args(["-c", &script, "maind", arg]).env("MALLOC_ARENA_MAX", "2").env("LD_LIBRARY_PATH", ":/libs").stdin(Stdio::piped());
        let child = self.env(&mut command).spawn().unwrap();
        if !kind.is_empty() {
            self.player(&format!("[{kind} mark=T{}] State changed from GST_STATE_READY to GST_STATE_PAUSED", child.id()));
        }
        child
    }
    /// Процесс, который сейчас держит устройство.
    fn holder(&self, device: &str) -> Option<String> {
        let pid = fs::read_to_string(self.dir.join(format!("pid_{}", device.replace(':', "")))).ok()?;
        fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| !s.contains(") Z ")).then_some(pid)
    }
    fn wait_holder(&self, device: &str) -> String {
        for _ in 0..100 {
            if let Some(pid) = self.holder(device) {
                return pid;
            }
            sleep(Duration::from_millis(10));
        }
        panic!("{device} никто не занял: {}", self.log());
    }
    fn log(&self) -> String {
        fs::read_to_string(self.dir.join("log")).unwrap_or_default()
    }
}

struct Hub(Child);
impl Drop for Hub {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Алиса останавливает музыку, как только на колонке начинается звук. Поэтому колонка занята ещё до трека,
/// и до самого конца её держит один и тот же процесс: между треками, на паузе, при смене трека.
#[test]
fn alice_keeps_the_speaker_between_tracks() {
    let lab = Lab::new("alice");
    lab.route(&[(MAIN, 0)]);
    let _hub = lab.hub();
    // Колонка занята ещё до первого трека: «дальше» Алиса выполняет молча, и потом было бы поздно.
    let early = lab.wait_holder(MAIN);

    // Ответ и трек готовятся почти одновременно, трек начинается после ответа.
    let mut voice = lab.alice("--mediad", "voice", "");
    sleep(Duration::from_millis(140));
    let mut first = lab.alice("--mediad", "audio stream=1", "");
    let speech = voice.stdin.take().unwrap();
    std::thread::spawn(move || { let mut speech = speech; speech.write_all(&frames(5_000_000, 60_000)) });
    let holder = lab.wait_holder(MAIN);
    assert_eq!(holder, early);
    assert!(voice.wait().unwrap().success());
    let mut input = first.stdin.take().unwrap();
    let begin = now_us();
    input.write_all(&frames(0, 4 * 48_000)).unwrap();
    let ahead = 4000 - (now_us() - begin) / 1000;
    let zero = lab.heard(MAIN).iter().find(|(_, tag)| *tag > 0).unwrap().0;
    eprintln!("трек зазвучал через {} мс, Алиса опережает звук на {ahead} мс", (zero - begin) / 1000);
    assert!(zero - begin < 600_000 && ahead < 700);

    // Пауза, продолжение, следующий трек готов заранее.
    sleep(Duration::from_millis(5000));
    assert_eq!(lab.holder(MAIN).as_ref(), Some(&holder), "на паузе колонка отпущена: {}", lab.log());
    input.write_all(&frames(500_000, 2 * 48_000)).unwrap();
    let mut second = lab.alice("--mediad", "audio stream=2", "");
    drop(input);
    let closing = now_us();
    assert!(first.wait().unwrap().success());
    assert!(now_us() - closing < 400_000, "Алиса ждёт закрытия {} мс", (now_us() - closing) / 1000);
    let mut input = second.stdin.take().unwrap();
    input.write_all(&frames(1_000_000, 3 * 48_000)).unwrap();
    assert_eq!(lab.holder(MAIN).as_ref(), Some(&holder));
    drop(input);
    assert!(second.wait().unwrap().success());
    sleep(Duration::from_millis(1000));

    let heard = lab.heard(MAIN);
    timeline(MAIN, &heard, 1..4 * 48_000);
    timeline(MAIN, &heard, 500_001..500_000 + 2 * 48_000);
    timeline(MAIN, &heard, 1_000_001..1_000_000 + 3 * 48_000);
    assert!(heard.iter().all(|(_, tag)| *tag < 5_000_000), "голос ушёл на колонку");
    let station = lab.heard("default");
    assert!(station.iter().all(|(_, tag)| *tag > 5_000_000), "музыка попала на Станцию");
    assert!(station[0].1 <= 5_000_960 && station.last().unwrap().1 > 5_058_000);
    // Музыка кончилась: колонка снова свободна.
    sleep(Duration::from_millis(6000));
    assert!(lab.holder(MAIN).is_none(), "колонка не отпущена: {}", lab.log());
    assert!(!lab.dir.join("dirty").exists(), "переменные Алисы достались проигрывателю");
}

/// Джарвис отвечает на колонке и поверх музыки Алисы, и на паузе. Колонку всё это время держит один процесс.
#[test]
fn jarvis_speaks_over_alice() {
    let lab = Lab::new("guest");
    lab.route(&[(MAIN, 0)]);
    let _hub = lab.hub();
    let holder = lab.wait_holder(MAIN);
    let mut alice = lab.alice("--mediad", "audio stream=1", "");
    let mut input = alice.stdin.take().unwrap();
    let answer = |first: u32| {
        let mut tee = lab.tee("a2dp");
        let begin = now_us();
        tee.stdin.take().unwrap().write_all(&frames(first, 96_000)).unwrap();
        assert!(tee.wait().unwrap().success());
        // Ядро судит по нам, что ответ отзвучал и пора слушать.
        let took = (now_us() - begin) / 1000;
        assert!((2200..2900).contains(&took), "ответ в 2 с занял {took} мс");
        begin
    };
    let begin = now_us();
    thread::scope(|s| {
        s.spawn(|| input.write_all(&frames(0, 8 * 48_000)).unwrap());
        sleep(Duration::from_millis(1500));
        answer(2_000_000);
    });
    sleep(Duration::from_millis(1200));
    // Пока звучат оба, номеров кадров не разобрать.
    let heard: Vec<_> = lab.heard(MAIN).into_iter().filter(|(t, _)| !(1_500_000..5_200_000).contains(&(t - begin))).collect();
    // Музыка под голос стихла, потом вернулась к прежней громкости и не отстала.
    let back = 6 * 48_000..8 * 48_000 - 960;
    let (before, after) = (timeline(MAIN, &heard, 1..48_000), timeline(MAIN, &heard, back));
    assert!((before - after).abs() < 8_000, "музыка сдвинулась на {} мс", (after - before) / 1000);

    let begin = answer(3_000_000);
    let heard = lab.heard(MAIN);
    let first = heard.iter().find(|(_, tag)| *tag > 3_000_000).expect("ответа нет на колонке");
    eprintln!("Джарвис на колонке через {} мс с кадра {}", (first.0 - begin) / 1000, first.1 - 3_000_000);
    assert!(first.1 <= 3_000_960 && first.0 - begin < 600_000);
    timeline(MAIN, &heard, 3_000_001..3_000_000 + 90_000);
    assert_eq!(lab.holder(MAIN), Some(holder), "колонку передавали: {}", lab.log());
    assert!(lab.heard("default").is_empty(), "Станция вмешалась зря");
    drop(input);
    alice.wait().unwrap();
}

/// Голос, сигналы, таймеры и всё непонятное остаются на Станции, даже когда подключена колонка.
#[test]
fn alice_speaks_from_the_station() {
    let lab = Lab::new("speech");
    lab.route(&[(MAIN, 0)]);
    let _hub = lab.hub();
    fs::write(lab.dir.join("timer.opus"), "").unwrap();
    let sound = lab.dir.join("timer.opus").display().to_string();
    let cases = [("--mediad", "voice", "", 400), ("--mediad", "", sound.as_str(), 400), ("--platformd", "", "", 400), ("--mediad", "", "", 1500)];
    for (i, (arg, kind, sound, limit)) in cases.into_iter().enumerate() {
        let first = i as u32 * 200_000;
        let mut alice = lab.alice(arg, kind, sound);
        let begin = now_us();
        alice.stdin.take().unwrap().write_all(&frames(first, 48_000)).unwrap();
        assert!(alice.wait().unwrap().success());
        let heard: Vec<_> = lab.heard("default").into_iter().filter(|(_, tag)| *tag > i64::from(first)).collect();
        let late = (heard[0].0 - begin) / 1000;
        eprintln!("{arg} «{kind}» {}: звук через {late} мс", if sound.is_empty() { "" } else { "с файлом" });
        assert!(heard[0].1 <= i64::from(first) + 960 && late < limit);
        assert!(heard.last().unwrap().1 > i64::from(first) + 46_000);
    }
    assert!(lab.heard(MAIN).is_empty());
}

/// Что бы ни случилось, Алиса продолжает писать, а музыка слышна: держателя нет, он упал посреди трека,
/// колонку отключили и подключили.
#[test]
fn alice_never_falls_silent() {
    let lab = Lab::new("rescue");
    lab.route(&[(MAIN, 0)]);
    let mut alice = lab.alice("--mediad", "audio stream=1", "");
    alice.stdin.take().unwrap().write_all(&frames(0, 96_000)).unwrap();
    assert!(alice.wait().unwrap().success());
    timeline("default", &lab.heard("default"), 1..90_000);

    let hub = lab.hub();
    let mut alice = lab.alice("--mediad", "audio stream=2", "");
    let mut input = alice.stdin.take().unwrap();
    let begin = now_us();
    std::thread::scope(|s| {
        s.spawn(|| input.write_all(&frames(1_000_000, 10 * 48_000)).unwrap());
        sleep(Duration::from_millis(2500));
        lab.route(&[]);
        sleep(Duration::from_millis(2500));
        lab.route(&[(MAIN, 0)]);
        sleep(Duration::from_millis(2500));
        drop(hub);
    });
    let took = (now_us() - begin) / 1000;
    assert!((8_500..11_500).contains(&took), "10 с музыки приняты за {took} мс");
    drop(input);
    assert!(alice.wait().unwrap().success());
    let mut all: Vec<_> = lab.heard("default").into_iter().chain(lab.heard(MAIN)).filter(|(_, tag)| *tag > 1_000_000).collect();
    all.sort();
    let hole = all.windows(2).map(|w| w[1].0 - w[0].0).max().unwrap() / 1000;
    eprintln!("самая длинная дыра {hole} мс, последний кадр {}\n{}", all.last().unwrap().1 - 1_000_000, lab.log());
    assert!(hole < 900 && all.last().unwrap().1 > 1_000_000 + 10 * 48_000 - 4_000);
    assert!(lab.heard(MAIN).iter().any(|(_, tag)| *tag > 1_000_000));
}

/// Динамик завис (его испортил кто-то другой): Алиса не должна зависнуть вместе с ним, а динамик оживает.
#[test]
fn alice_survives_a_hung_station() {
    let lab = Lab::new("hung");
    lab.route(&[]);
    lab.set("hung", "default");
    let mut alice = lab.alice("--mediad", "voice", "");
    let mut input = alice.stdin.take().unwrap();
    let begin = now_us();
    input.write_all(&frames(0, 5 * 48_000)).unwrap();
    drop(input);
    alice.wait().unwrap();
    let took = (now_us() - begin) / 1000;
    let heard = lab.heard("default");
    eprintln!("5 с речи заняли {took} мс, прозвучало {} порций\n{}", heard.len(), lab.log());
    assert!(took < 9_000 && heard.len() > 100);
}

/// Плагин включили посреди трека, или колонку подключили позже. Занять её сейчас — значит оборвать музыку,
/// поэтому она доигрывает на Станции, а после паузы продолжается на колонке.
#[test]
fn alice_moves_to_the_speaker_after_a_pause() {
    let lab = Lab::new("late");
    lab.route(&[(MAIN, 0)]);
    lab.player("[audio stream=1 mark=Old] Notification: Start");
    let _hub = lab.hub();
    sleep(Duration::from_millis(800));
    assert!(lab.holder(MAIN).is_none(), "музыка на Станции оборвана");

    // «Дальше»: новый трек начинается сразу, без ответа.
    let mut alice = lab.alice("--mediad", "audio stream=2", "");
    lab.player("[audio stream=2 mark=New] Notification: Start");
    lab.player("[audio stream=1 mark=Old] Notification: End");
    let mut input = alice.stdin.take().unwrap();
    input.write_all(&frames(0, 2 * 48_000)).unwrap();
    assert!(lab.holder(MAIN).is_none(), "музыка на Станции оборвана: {}", lab.log());
    lab.player("[audio stream=2 mark=New] Notification: Paused");
    sleep(Duration::from_millis(4500));
    let holder = lab.wait_holder(MAIN);
    lab.player("[audio stream=2 mark=New] Notification: Resumed");
    input.write_all(&frames(500_000, 3 * 48_000)).unwrap();
    drop(input);
    assert!(alice.wait().unwrap().success());
    sleep(Duration::from_millis(700));
    assert_eq!(lab.holder(MAIN).as_ref(), Some(&holder));
    timeline("default", &lab.heard("default"), 1..90_000);
    timeline(MAIN, &lab.heard(MAIN), 500_001..500_000 + 3 * 48_000);
    eprintln!("{}", lab.log());
}

/// Случай с Мини 2: Джарвис ещё договаривал, когда Алиса уже включила трек. Передать ей колонку в этот миг —
/// значит остановить трек, поэтому никто её не передаёт. Музыка Джарвиса на паузе Алисе тоже не мешает,
/// даже если его поток открыт: пустой (ядро 0.11.7) или с тишиной (новее).
#[test]
fn nobody_hands_the_speaker_over() {
    for silence in [false, true] {
        let lab = Lab::new(if silence { "zeros" } else { "empty" });
        lab.route(&[(MAIN, 0)]);
        let _hub = lab.hub();
        let holder = lab.wait_holder(MAIN);
        let mut tee = lab.tee("a2dp");
        let mut music = tee.stdin.take().unwrap();
        feed(&mut music, 0, 2000);
        let zeros = |music: &mut std::process::ChildStdin, ms: i64| {
            let begin = now_us();
            for k in 0..ms / 20 {
                at(begin + k * 20_000);
                if silence {
                    music.write_all(&[0; 960 * 4]).unwrap();
                }
            }
        };
        // Трек Алисы начинается сразу, без паузы.
        let mut alice = lab.alice("--mediad", "audio stream=1", "");
        let mut input = alice.stdin.take().unwrap();
        thread::scope(|s| {
            s.spawn(|| input.write_all(&frames(1_000_000, 4 * 48_000)).unwrap());
            zeros(&mut music, 4600);
        });
        drop(input);
        alice.wait().unwrap();
        let begin = now_us();
        feed(&mut music, 200_000, 2000);
        drop(music);
        assert!(tee.wait().unwrap().success());
        let heard = lab.heard(MAIN);
        // Первые секунды трек звучал тише: Джарвис только что замолчал.
        timeline(MAIN, &heard, 1_100_000..1_000_000 + 4 * 48_000);
        timeline(MAIN, &heard, 1..90_000);
        let first = heard.iter().find(|(t, tag)| *t > begin && (200_001..1_000_000).contains(tag)).expect("музыка Джарвиса не продолжилась");
        eprintln!("тишина нулями: {silence}; Джарвис продолжил через {} мс с кадра {}", (first.0 - begin) / 1000, first.1 - 200_000);
        assert!(first.1 <= 200_960 && first.0 - begin < 700_000);
        assert_eq!(lab.holder(MAIN), Some(holder), "колонку передавали: {}", lab.log());
        assert!(lab.heard("default").is_empty(), "Станция вмешалась зря");
    }
}

/// «Переключись на Spotify»: музыка Алисы уходит на Станцию, а колонку по-прежнему держим мы.
#[test]
fn alice_stays_off_the_speaker_when_told() {
    let lab = Lab::new("off");
    let route = |off: bool| {
        fs::write(lab.dir.join("tmp"), json!({"lag": 200, "pid": std::process::id(), "outputs": [{"device": MAIN, "delay": 0}], "alice_off": off, "settled": {MAIN: 0}}).to_string()).unwrap();
        fs::rename(lab.dir.join("tmp"), lab.dir.join("outputs.json")).unwrap();
    };
    route(true);
    let _hub = lab.hub();
    let holder = lab.wait_holder(MAIN);
    for (off, first, device) in [(true, 0, "default"), (false, 500_000, MAIN)] {
        route(off);
        sleep(Duration::from_millis(400));
        let mut alice = lab.alice("--mediad", "audio stream=1", "");
        alice.stdin.take().unwrap().write_all(&frames(first, 96_000)).unwrap();
        assert!(alice.wait().unwrap().success());
        sleep(Duration::from_millis(500));
        timeline(device, &lab.heard(device), i64::from(first) + 1..i64::from(first) + 90_000);
    }
    assert!(lab.heard(MAIN).iter().all(|(_, tag)| *tag > 500_000));
    assert_eq!(lab.holder(MAIN), Some(holder));
}
