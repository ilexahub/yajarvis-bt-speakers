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
    thread::sleep,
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
    let value = |key: &str| args[args.iter().position(|a| *a == key).unwrap() + 1];
    let name = value("-D").trim_start_matches("bluealsa_direct:DEV=").trim_end_matches(",PROFILE=a2dp").replace(':', "");
    let primed: i64 = value("-R").parse().unwrap();
    sleep(Duration::from_millis(90));
    let dir = std::env::var("FAKE_LOG").unwrap();
    let is = |state: &str| Path::new(&format!("{dir}/{state}_{name}")).exists();
    if is("gone") {
        std::process::exit(1);
    }
    if is("slow") {
        sleep(Duration::from_millis(1000));
    }
    let mut log = fs::OpenOptions::new().append(true).create(true).open(format!("{dir}/{name}")).unwrap();
    let mut waiting: Vec<u32> = vec![];
    let mut tail: Option<i64> = None;
    let mut chunk = vec![0; 960 * 4];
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
}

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
