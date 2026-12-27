// SPDX-License-Identifier: GPL-3.0-or-later

//! Раздача звука. Ядро думает, что играет на одну Bluetooth-колонку, а ALSA отдаёт каждый его поток сюда
//! (см. `alsa.rs`), и мы проигрываем его на всех колонках сразу так, чтобы они звучали вместе.
//!
//! Если колонка отключилась, разрядилась или ушла из зоны, музыку подхватывает динамик Станции: само ядро
//! замечает пропажу только через несколько секунд, а до того приняло бы её за ошибку и остановило музыку.
//!
//! Для ядра этот процесс и есть колонка: вход читаем в темпе игры и выходим, когда звук закончился.
//! Падать нельзя: ядро примет это за ошибку вывода и остановит музыку.

use crate::{alsa::DIRECT, hub};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, VecDeque},
    io::{self, Read, Write},
    os::fd::AsRawFd,
    os::unix::net::UnixDatagram,
    os::unix::process::CommandExt,
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Куда раздавать. Файл пишет плагин, меняться он может прямо во время музыки.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Route {
    /// На сколько миллисекунд Bluetooth-колонка звучит позже, чем ей отдали звук.
    pub lag: u64,
    /// Процесс плагина: если его больше нет, раздачу прекращаем.
    pub pid: u32,
    pub outputs: Vec<Output>,
    /// Музыку Алисы на колонку не пускать.
    pub alice_off: bool,
    /// Подключённые колонки и время, когда они проснутся, мс Unix-времени. 0 — давно подключена.
    pub settled: HashMap<String, u64>,
}

/// Столько колонка молчит после подключения, хотя звук уже принимает. У Ginzzu-204 намерено три секунды.
pub const SETTLE: Duration = Duration::from_millis(3500);

pub fn unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |t| t.as_millis() as u64)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Output {
    /// MAC колонки или `default` — динамик самой Станции.
    pub device: String,
    /// На сколько миллисекунд позже отдавать звук, чтобы он совпал с остальными.
    pub delay: u64,
}

pub const STATION: &str = "default";

/// Начинаем, когда набралось столько звука…
const ENOUGH: Duration = Duration::from_millis(300);
/// …или прошло столько времени: музыку ядро присылает порциями по 125 мс без запаса.
const PATIENCE: Duration = Duration::from_millis(130);
/// На сколько читаем вперёд. Дальше ядро ждёт, как ждало бы настоящую колонку.
const AHEAD: Duration = Duration::from_millis(500);
/// Сколько звука держим в устройстве наперёд и с какого запаса оно начинает играть.
const LEAD: Duration = Duration::from_millis(140);
const PRIMED: Duration = Duration::from_millis(100);
/// Больше этого не храним: отставшая колонка догонит, пропустив лишнее.
const KEEP: Duration = Duration::from_secs(5);
/// Колонка пропала, если отстала от музыки настолько. Дальше играет Станция.
const LOST: Duration = Duration::from_millis(700);
/// Обычно звук принимают сразу. Дольше — значит, связь пропадала.
const STUCK: Duration = Duration::from_millis(300);
/// После стольких отказов подряд ясно, что колонку в ближайшее время не отпустят.
const REFUSALS: u32 = 3;
/// Колонка вернулась, если играет без отставания уже столько. Станция замолкает.
const FOUND: Duration = Duration::from_millis(1000);
/// Столько тишины значит, что музыка на паузе. Колонка принимает один поток, поэтому зря её не занимаем.
const QUIET: Duration = Duration::from_millis(1500);
/// Расхождение, которое не слышно и поправлять не нужно.
const SLACK: Duration = Duration::from_millis(8);

#[derive(Clone, Copy)]
pub struct Format {
    rate: u32,
    channels: u32,
    name: &'static str,
    frame: usize,
}

impl Format {
    pub fn read(rate: &str, channels: &str, name: &str) -> Option<Self> {
        let known = [("U8", 1), ("S16_LE", 2), ("S24_3LE", 3), ("S24_LE", 4), ("S32_LE", 4), ("FLOAT_LE", 4)];
        let (name, sample) = known.into_iter().find(|(n, _)| *n == name)?;
        let (rate, channels) = (rate.parse().ok()?, channels.parse().ok()?);
        ((8_000..=192_000).contains(&rate) && (1..=8).contains(&channels))
            .then_some(Self { rate, channels, name, frame: sample * channels as usize })
    }

    pub fn time(&self, bytes: usize) -> Duration {
        Duration::from_secs_f64((bytes / self.frame) as f64 / f64::from(self.rate))
    }

    fn bytes(&self, time: Duration) -> usize {
        (time.as_secs_f64() * f64::from(self.rate)).round() as usize * self.frame
    }
}

/// Кусок звука. `run` — непрерывный отрезок: после паузы начинается новый, со своим временем начала.
struct Chunk {
    run: Arc<OnceLock<Instant>>,
    /// Когда пришёл первый кусок отрезка.
    begun: Instant,
    offset: Duration,
    data: Vec<u8>,
    /// Не тишина. Новое ядро между звуками присылает нули.
    loud: bool,
}

#[derive(Default)]
struct Track {
    first: u64,
    chunks: VecDeque<Arc<Chunk>>,
    held: usize,
    ended: bool,
}

struct Shared {
    /// С какого времени ждём колонку.
    born: Mutex<Instant>,
    /// Музыка на паузе: колонку отпустили, чтобы её могла занять Алиса.
    quiet: AtomicBool,
    /// Хоть одно устройство открылось.
    opened: AtomicBool,
    /// Сколько раз открыть не удалось: колонка занята другим потоком или отключилась.
    refusals: AtomicU32,
    /// Играет Алиса: её прошлый трек ещё может доигрывать и занимать колонку, поэтому отказам не удивляемся.
    patient: bool,
    track: Mutex<Track>,
    news: Condvar,
    /// Самая большая задержка среди колонок, мс.
    delay: AtomicU64,
    /// Запаздывание Bluetooth, мс.
    lag: AtomicU64,
    /// Внешняя колонка сейчас звучит, а динамик Станции молчит: его ядро слышит само.
    echo: AtomicBool,
}

impl Shared {
    fn new(patient: bool) -> Self {
        Self {
            patient,
            born: Mutex::new(Instant::now()),
            quiet: AtomicBool::default(),
            opened: AtomicBool::default(),
            refusals: AtomicU32::default(),
            track: Mutex::default(),
            news: Condvar::default(),
            delay: AtomicU64::default(),
            lag: AtomicU64::default(),
            echo: AtomicBool::default(),
        }
    }

    fn waited(&self) -> Duration {
        self.born.lock().unwrap_or_else(|e| e.into_inner()).elapsed()
    }

    /// Всё, что прислали, давно отзвучало.
    fn silent(&self, format: Format) -> bool {
        let track = self.track();
        let last = track.chunks.iter().rev().find(|c| c.loud).or(track.chunks.front());
        let end = last.and_then(|c| Some(*c.run.get()? + c.offset + format.time(c.data.len())));
        !track.ended && end.is_some_and(|end| end + QUIET < Instant::now())
    }

    /// Можно начинать: есть на чём играть. Иначе колонка, которая ещё открывается, пропустила бы начало фразы.
    fn ready(&self) -> bool {
        self.opened.load(Ordering::Relaxed) || self.waited() > LOST * 3
    }

    /// Нужные колонки так и не открылись: пора звать Станцию.
    fn hopeless(&self) -> bool {
        let tired = !self.patient && self.refusals.load(Ordering::Relaxed) >= REFUSALS || self.waited() > LOST * 2;
        tired && !self.opened.load(Ordering::Relaxed) && !self.quiet.load(Ordering::Relaxed)
    }

    /// Номер последнего куска, который должен был прозвучать `late` назад или раньше.
    fn overdue(&self, late: Duration) -> Option<u64> {
        let late = late + Duration::from_millis(self.delay.load(Ordering::Relaxed));
        let track = self.track();
        let old = |c: &Arc<Chunk>| c.run.get().is_some_and(|start| (*start + c.offset + late) < Instant::now());
        track.chunks.iter().rposition(old).map(|i| track.first + i as u64)
    }

    fn track(&self) -> MutexGuard<'_, Track> {
        self.track.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// `tee <маршрут> <MAC> <профиль> <частота> <каналы> <формат>`. Вместо MAC может быть `default`: тогда играет
/// Алиса, и динамик Станции нужен, только если больше не на чем.
pub fn run(args: &[String]) {
    // От aplay достались и его соединения со звуковой системой: здесь они не нужны.
    (3..256).for_each(|fd| unsafe {
        libc::close(fd);
    });
    let mut input = io::stdin().lock();
    if let [route, main, profile, rate, channels, format] = args
        && profile == "a2dp"
        && let Some(format) = Format::read(rate, channels, format)
    {
        // В канале по умолчанию помещается треть секунды: «тише» и «стоп» доходили бы с опозданием.
        unsafe { libc::fcntl(input.as_raw_fd(), libc::F_SETPIPE_SZ, 16 * 1024) };
        share(&mut input, route, main, format);
        return;
    }
    // Микрофон гарнитуры или незнакомый формат: просто не мешаем.
    let _ = io::copy(&mut input, &mut io::sink());
}

/// `aplay`, который отдаёт нам звук. Получив «стоп», он снимает свой обработчик сигнала:
/// так прерванный звук отличается от доигранного.
struct Source {
    pid: u32,
    handled: bool,
}

impl Source {
    fn new() -> Self {
        let pid = std::os::unix::process::parent_id();
        Self { pid, handled: Self::handles(pid) }
    }
    fn handles(pid: u32) -> bool {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
        let caught = status.lines().find_map(|l| l.strip_prefix("SigCgt:"));
        let caught = caught.and_then(|v| u64::from_str_radix(v.trim(), 16).ok()).unwrap_or(0);
        let both = 1 << (libc::SIGINT - 1) | 1 << (libc::SIGTERM - 1);
        caught & both == both
    }
    fn interrupted(&self) -> bool {
        self.handled && !Self::handles(self.pid)
    }
}

fn share(input: &mut impl Read, route: &str, main: &str, format: Format) {
    let source = Source::new();
    // Колонку держит музыка Алисы: отдаём звук ей, там его смешают.
    if main != STATION
        && format.name == "S16_LE"
        && let Some(mut hub) = hub::join(Path::new(route), format.rate, format.channels)
    {
        loop {
            match hub::answered(&mut hub) {
                Some(true) => return,
                Some(false) => break,
                None if source.interrupted() => return,
                None => {}
            }
        }
    }
    let shared = Arc::new(Shared::new(main == STATION));
    let main = if main == STATION { main.to_owned() } else { main.to_uppercase() };
    let (watch, path) = (shared.clone(), route.to_owned());
    let _ = thread::Builder::new().spawn(move || supervise(&watch, Path::new(&path), &main, format));
    if format.name == "S16_LE" && format.rate == 48_000 {
        let echo = shared.clone();
        let _ = thread::Builder::new().spawn(move || refer(&echo, format));
    }

    let mut run: Arc<OnceLock<Instant>> = Arc::default();
    let mut begun = Instant::now();
    let mut length = Duration::ZERO;
    let mut rest = Vec::new();
    let mut buf = vec![0; 8 * 1024];
    loop {
        // Ждём, пока сыграет то, что уже прочитано.
        while run.get().map_or(length, |start| (*start + length).saturating_duration_since(Instant::now())) > AHEAD {
            if source.interrupted() {
                return;
            }
            if shared.ready() {
                let _ = run.set(Instant::now() + LEAD);
            }
            thread::sleep(Duration::from_millis(10));
        }
        let n = match input.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        let now = Instant::now();
        rest.extend_from_slice(&buf[..n]);
        let whole = rest.len() / format.frame * format.frame;
        let data: Vec<u8> = rest.drain(..whole).collect();
        let loud = data.iter().any(|b| *b != 0);
        if shared.quiet.load(Ordering::Relaxed) {
            if !loud {
                continue;
            }
            *shared.born.lock().unwrap_or_else(|e| e.into_inner()) = now;
            shared.quiet.store(false, Ordering::Relaxed);
        }
        // Звук прервался, и этот кусок уже не успеть отдать вовремя: начинаем отсчёт заново.
        if length.is_zero() || run.get().is_some_and(|start| now + PRIMED > *start + length) {
            (run, begun, length) = (Arc::default(), now, Duration::ZERO);
        }
        let time = format.time(data.len());
        let mut track = shared.track();
        track.held += data.len();
        track.chunks.push_back(Arc::new(Chunk { run: run.clone(), begun, offset: length, data, loud }));
        while track.held > format.bytes(KEEP) {
            let Some(old) = track.chunks.pop_front() else { break };
            track.held -= old.data.len();
            track.first += 1;
        }
        length += time;
        if length >= ENOUGH && shared.ready() {
            let _ = run.set(now + LEAD);
        }
        drop(track);
        shared.news.notify_all();
    }

    // Звук кончился, а играть его ещё не на чем: ждём колонку или Станцию.
    while run.get().is_none() && !shared.ready() {
        // Запоздалый щелчок хуже, чем никакого.
        if source.interrupted() || length < LOST && shared.hopeless() {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    // Если его не прервали, даём всем колонкам доиграть: пока мы здесь, ядро считает, что звук идёт.
    let _ = run.set(Instant::now() + LEAD);
    shared.track().ended = true;
    shared.news.notify_all();
    let end = run.get().map_or_else(Instant::now, |start| *start + length);
    loop {
        let left = (end + Duration::from_millis(shared.delay.load(Ordering::Relaxed) + 30)).saturating_duration_since(Instant::now());
        if left.is_zero() || source.interrupted() {
            return;
        }
        thread::sleep(left.min(Duration::from_millis(20)));
    }
}

struct Player {
    stop: Arc<AtomicBool>,
    delay: Arc<AtomicU64>,
    /// Номер куска, который предстоит отдать.
    next: Arc<AtomicU64>,
}

/// Следит за маршрутом: запускает и останавливает колонки, меняет их задержку на ходу,
/// а если все они пропали, включает Станцию.
fn supervise(shared: &Arc<Shared>, path: &Path, main: &str, format: Format) {
    let mut players: HashMap<String, Player> = HashMap::new();
    let (mut wanted, mut lag) = (vec![], 0);
    let mut settled = HashMap::new();
    let mut rescue = false;
    let mut playing_since: Option<Instant> = None;
    // Если колонку держит музыка Алисы, просим уступить. Просьба действует, пока живо соединение.
    let mut asked = None;
    for tick in 0u64.. {
        if main != STATION {
            // Сначала колонку отпускают проигрыватели, и только потом её сможет занять Алиса.
            if shared.quiet.load(Ordering::Relaxed) {
                asked = None;
            } else if asked.is_some() && shared.silent(format) {
                shared.quiet.store(true, Ordering::Relaxed);
                shared.opened.store(false, Ordering::Relaxed);
                shared.refusals.store(0, Ordering::Relaxed);
                (rescue, playing_since) = (false, None);
                // Недоигранная тишина не нужна, а колонка, которая её не сыграла, не считается пропавшей.
                let mut track = shared.track();
                track.first += track.chunks.len() as u64;
                track.chunks.clear();
                track.held = 0;
            } else if asked.as_ref().is_none_or(|hub| !hub::alive(hub)) {
                // Держатель мог и перезапуститься.
                asked = hub::ask(path);
            }
        }
        if tick % 3 == 0 {
            (wanted, lag, settled) = read_route(path, main);
        }
        // Все внешние колонки ещё просыпаются: пусть пока слышно хотя бы Станцию.
        // Плагин работает, а колонку ещё не видел — значит, она подключилась только что.
        let new = !settled.is_empty() && shared.waited() < SETTLE;
        let asleep = |o: &Output| settled.get(&o.device).map_or(new, |at| *at > unix_ms());
        let waking = wanted.iter().all(|o| o.device != STATION && asleep(o));
        // Динамик Станции, включённый на подмену, за живую колонку не считаем.
        let (overdue, asleep) = (shared.overdue(LOST), shared.overdue(LOST * 2));
        let hopeless = rescue || shared.hopeless();
        let lost = |p: &Player| match p.next.load(Ordering::Relaxed) {
            // Ещё не играла: колонке нужно время проснуться.
            0 => hopeless || asleep.is_some(),
            next => overdue.is_some_and(|chunk| next <= chunk),
        };
        let asked = |device: &str| wanted.iter().any(|o| o.device == device);
        if !players.is_empty() && players.iter().filter(|(device, _)| asked(device)).all(|(_, p)| lost(p)) {
            (rescue, playing_since) = (true, None);
        } else if playing_since.get_or_insert_with(Instant::now).elapsed() > FOUND {
            rescue = false;
        }

        shared.lag.store(lag, Ordering::Relaxed);
        let sounds = players.values().any(|p| p.next.load(Ordering::Relaxed) > 0 && !lost(p));
        shared.echo.store(sounds && !rescue && !waking && !asked(STATION), Ordering::Relaxed);
        let base = wanted.iter().map(|o| o.delay).min().unwrap_or(0);
        let mut outputs = wanted.clone();
        if (rescue || waking) && !asked(STATION) {
            // Просыпающаяся колонка зазвучит с запаздыванием: Станция играет с ним же, и перехода не слышно.
            let late = if rescue { 0 } else { lag };
            outputs.push(Output { device: STATION.into(), delay: base + late });
        }
        shared.delay.store(outputs.iter().map(|o| o.delay - base).max().unwrap_or(0), Ordering::Relaxed);
        players.retain(|device, player| {
            let keep = outputs.iter().any(|o| o.device == *device);
            player.stop.store(!keep, Ordering::Relaxed);
            keep
        });
        for output in outputs {
            let delay = output.delay - base;
            if let Some(player) = players.get(&output.device) {
                player.delay.store(delay, Ordering::Relaxed);
                continue;
            }
            let player = Player { stop: Arc::default(), delay: Arc::new(AtomicU64::new(delay)), next: Arc::default() };
            let (shared, device) = (shared.clone(), output.device.clone());
            let (stop, delay, next) = (player.stop.clone(), player.delay.clone(), player.next.clone());
            if thread::Builder::new().spawn(move || play(&shared, &device, format, &stop, &delay, &next)).is_ok() {
                players.insert(output.device, player);
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// Куда играть, запаздывание Bluetooth и подключённые колонки (пусто — плагин выключен, спросить не у кого).
fn read_route(path: &Path, main: &str) -> (Vec<Output>, u64, HashMap<String, u64>) {
    let route = std::fs::read(path).ok().and_then(|raw| serde_json::from_slice::<Route>(&raw).ok());
    let route = route.unwrap_or(Route { lag: LAG, ..Route::default() });
    let alive = route.pid > 0 && Path::new(&format!("/proc/{}", route.pid)).exists();
    let (mut outputs, mut settled) = if alive { (route.outputs, route.settled) } else { Default::default() };
    if alive {
        // Динамик Станции не спит никогда. Заодно непустой список говорит, что плагин на месте.
        settled.insert(STATION.to_owned(), 0);
    }
    if if main == STATION { outputs.is_empty() } else { outputs.iter().all(|o| o.device != main) } {
        // Колонку, которую выбрало ядро, играем всегда, даже если плагин уже выключен.
        outputs.push(Output { device: main.to_owned(), delay: 0 });
    }
    (outputs, route.lag, settled)
}

/// Пускать ли на колонку музыку Алисы.
pub fn alice_allowed(path: &Path) -> bool {
    let route = std::fs::read(path).ok().and_then(|raw| serde_json::from_slice::<Route>(&raw).ok());
    route.is_none_or(|route| !route.alice_off)
}

/// Обычное запаздывание Bluetooth-колонки, мс.
pub const LAG: u64 = 200;
/// Опорный звук должен опередить эхо в микрофоне: опоздавший эхоподавление использовать не может.
const EARLY: Duration = Duration::from_millis(60);
const SPARE: Duration = Duration::from_millis(30);
/// Сюда ядро и само отдаёт звук динамика, когда аппаратной петли нет.
const REFERENCE: &str = "/tmp/jarvisd/ref.sock";

/// Опорный звук для эхоподавления Станции. Динамик Станции её микрофоны вычитают сами, а про внешнюю
/// колонку не знают: ответ Джарвиса возвращается в микрофон, и он перебивает сам себя.
fn refer(shared: &Shared, format: Format) {
    let path = std::env::var("BT_SPEAKERS_REF").unwrap_or_else(|_| REFERENCE.into());
    let Ok(socket) = UnixDatagram::unbound() else { return };
    // Приёмник не успевает — пропускаем: звук важнее.
    let _ = socket.set_nonblocking(true);
    let mut next = 0;
    // До какого момента приёмнику хватит отданного.
    let mut supplied: Option<Instant> = None;
    loop {
        let (chunk, start) = match upcoming(shared, &mut next) {
            Upcoming::Sound(chunk, start) => (chunk, start),
            Upcoming::Wait => continue,
            Upcoming::End => return,
        };
        let lag = Duration::from_millis(shared.lag.load(Ordering::Relaxed));
        // Приёмник забирает звук в темпе игры, поэтому время задаёт отправка первой порции.
        // Остальные шлём с запасом: опоздай хоть одна, и получился бы разрыв.
        let at = start + chunk.offset + lag;
        let early = if supplied.is_some_and(|until| until > Instant::now()) { EARLY + SPARE } else { EARLY };
        let ahead = at.saturating_duration_since(Instant::now() + early);
        if !ahead.is_zero() {
            thread::sleep(ahead.min(Duration::from_millis(20)));
            continue;
        }
        next += 1;
        let time = format.time(chunk.data.len());
        // Звук, который не прозвучал, отправлять нельзя: он встал бы в очередь за настоящим и сдвинул его.
        if !shared.echo.load(Ordering::Relaxed) || at + time < Instant::now() {
            continue;
        }
        supplied = Some(supplied.unwrap_or_else(Instant::now).max(Instant::now()) + time);
        let mono: Vec<u8> = chunk.data.chunks_exact(format.frame).flat_map(|frame| {
            let sum: i32 = frame.chunks_exact(2).map(|s| i32::from(i16::from_le_bytes([s[0], s[1]]))).sum();
            ((sum / format.channels as i32) as i16).to_le_bytes()
        }).collect();
        for part in mono.chunks(4096) {
            let _ = socket.send_to(part, &path);
        }
    }
}

pub fn aplay() -> String {
    let bin = std::env::var("BT_SPEAKERS_APLAY").unwrap_or_else(|_| "/usr/bin/aplay".into());
    if Path::new(&bin).exists() { bin } else { "aplay".into() }
}

/// Процесс не переживёт того, кто его запустил, чем бы тот ни кончился.
pub fn die_together(command: &mut Command, signal: libc::c_int) {
    unsafe {
        command.pre_exec(move || {
            libc::prctl(libc::PR_SET_PDEATHSIG, signal);
            Ok(())
        });
    }
}

/// Дольше динамик Станции порцию не держит. Если держит, он завис, и открыть его надо заново.
pub const HUNG: Duration = Duration::from_secs(2);

/// Закрыть динамик Станции. Убивать `aplay` нельзя: динамик общий для всех программ, и смеситель ALSA (dmix)
/// остаётся с испорченным состоянием. Тогда следующий, кто откроет динамик, зависает, а с ним и вся Станция.
/// По SIGINT `aplay` отсоединяется сам.
pub fn release(child: &mut Child) {
    let gone = |child: &mut Child| !matches!(child.try_wait(), Ok(None));
    // Обработчик сигнала появляется не сразу, а без него сигнал — то же убийство.
    for _ in 0..50 {
        if gone(child) {
            return;
        }
        if Source::handles(child.id()) {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    unsafe { libc::kill(child.id() as i32, libc::SIGINT) };
    drop(child.stdin.take());
    for _ in 0..100 {
        if gone(child) {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Записать целиком, но не ждать дольше `limit`. Канал должен быть неблокирующим.
pub fn write_within(pipe: &mut ChildStdin, mut data: &[u8], limit: Duration) -> io::Result<()> {
    let begun = Instant::now();
    while !data.is_empty() {
        match pipe.write(data) {
            Ok(n) => data = &data[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                let left = limit.checked_sub(begun.elapsed()).ok_or(io::ErrorKind::TimedOut)?;
                let mut poll = libc::pollfd { fd: pipe.as_raw_fd(), events: libc::POLLOUT, revents: 0 };
                unsafe { libc::poll(&mut poll, 1, left.as_millis() as i32 + 1) };
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

pub fn unblock(pipe: &ChildStdin) {
    unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, libc::O_WRONLY | libc::O_NONBLOCK) };
}

/// Порция, которой `aplay` читает звук.
const PERIOD: Duration = Duration::from_millis(20);

/// Запущенный `aplay`.
struct Device {
    child: Child,
    /// Динамик самой Станции.
    station: bool,
    /// Когда прозвучит следующий отданный байт. None: устройство ещё копит запас и молчит.
    cursor: Option<Instant>,
    /// Сколько накоплено, пока молчит.
    pending: Duration,
    written: usize,
}

impl Drop for Device {
    fn drop(&mut self) {
        if self.station {
            return release(&mut self.child);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Device {
    fn open(device: &str, format: Format) -> io::Result<Self> {
        let target = if device == STATION { STATION.to_owned() } else { format!("{DIRECT}:DEV={device},PROFILE=a2dp") };
        let mut command = Command::new(aplay());
        command.args(["-q", "-D", &target, "-t", "raw", "-f", format.name]);
        command.args(["-r", &format.rate.to_string(), "-c", &format.channels.to_string()]);
        command.args(["-B", "240000", "-F", "20000", "-R", &PRIMED.as_micros().to_string()]);
        command.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
        let station = device == STATION;
        die_together(&mut command, if station { libc::SIGINT } else { libc::SIGKILL });
        let child = command.spawn()?;
        let input = child.stdin.as_ref().ok_or(io::ErrorKind::BrokenPipe)?;
        // В большой канал звук ушёл бы раньше, чем устройство откроется, и время было бы не узнать.
        unsafe { libc::fcntl(input.as_raw_fd(), libc::F_SETPIPE_SZ, 4096) };
        if station {
            unblock(input);
        }
        let mut opened = Self { child, station, cursor: None, pending: Duration::ZERO, written: 0 };
        // Первая страница ложится в канал сразу, вторую примут, только когда устройство открыто.
        opened.write(&vec![0; 8192 / format.frame * format.frame], format)?;
        Ok(opened)
    }

    /// Когда прозвучит следующий байт, если отдать его сейчас.
    fn next(&mut self, format: Format) -> Instant {
        let now = Instant::now();
        if self.cursor.is_some_and(|at| at < now) {
            // Всё доиграло: устройство остановилось и снова копит. Неполная порция осталась у aplay.
            self.cursor = None;
            self.pending = format.time(self.written % format.bytes(PERIOD));
        }
        self.cursor.unwrap_or(now + self.pending)
    }

    fn write(&mut self, data: &[u8], format: Format) -> io::Result<()> {
        let input = self.child.stdin.as_mut().ok_or(io::ErrorKind::BrokenPipe)?;
        if self.station { write_within(input, data, HUNG)? } else { input.write_all(data)? }
        self.written += data.len();
        let time = format.time(data.len());
        match &mut self.cursor {
            Some(at) => *at += time,
            None => {
                self.pending += time;
                if self.pending >= PRIMED {
                    self.cursor = Some(Instant::now() + self.pending);
                }
            }
        }
        Ok(())
    }

    fn silence(&mut self, time: Duration, format: Format) -> io::Result<()> {
        self.write(&vec![0; format.bytes(time)], format)
    }

    /// Звук кончается: дополнить последнюю порцию, иначе её хвост прозвучал бы только после паузы.
    fn round_off(&mut self, format: Format) -> io::Result<()> {
        let rest = self.written % format.bytes(PERIOD);
        let ending = self.cursor.is_some_and(|at| at < Instant::now() + PRIMED);
        if ending && rest > 0 { self.write(&vec![0; format.bytes(PERIOD) - rest], format) } else { Ok(()) }
    }
}

fn play(shared: &Shared, name: &str, format: Format, stop: &AtomicBool, delay: &AtomicU64, done: &AtomicU64) {
    let mut device: Option<Device> = None;
    let mut retry = Duration::from_millis(100);
    let mut next = 0;
    while !stop.load(Ordering::Relaxed) {
        if shared.quiet.load(Ordering::Relaxed) {
            device = None;
            thread::sleep(Duration::from_millis(10));
            continue;
        }
        // Открываем заранее, ещё до начала звука: на это уходит заметное время.
        let Some(open) = device.as_mut() else {
            match Device::open(name, format) {
                Ok(opened) => {
                    (device, retry) = (Some(opened), Duration::from_millis(100));
                    shared.opened.store(true, Ordering::Relaxed);
                }
                // Колонку ещё не отпустил прошлый поток или она отключилась.
                Err(_) => {
                    shared.refusals.fetch_add(1, Ordering::Relaxed);
                    thread::sleep(retry);
                    retry = (retry * 2).min(Duration::from_secs(2));
                }
            }
            continue;
        };
        let (chunk, start) = match upcoming(shared, &mut next) {
            Upcoming::Sound(chunk, start) => (chunk, start),
            Upcoming::Wait => {
                if open.round_off(format).is_err() {
                    device = None;
                }
                continue;
            }
            Upcoming::End => return finish(device, format),
        };
        let due = start + chunk.offset + Duration::from_millis(delay.load(Ordering::Relaxed));
        let ahead = due.saturating_duration_since(Instant::now());
        if ahead > LEAD {
            thread::sleep((ahead - LEAD).min(Duration::from_millis(50)));
            continue;
        }
        next += 1;
        let begun = Instant::now();
        match send(open, &chunk.data, due, format) {
            // Связь подвисала: сколько звука застряло внутри, неизвестно, поэтому открываем колонку заново.
            Ok(()) if begun.elapsed() > STUCK => device = None,
            Ok(()) => done.store(next, Ordering::Relaxed),
            Err(_) => device = None,
        }
    }
}

enum Upcoming {
    /// Кусок и время начала его отрезка.
    Sound(Arc<Chunk>, Instant),
    /// Пока нечего играть или рано.
    Wait,
    /// Всё сыграно, и больше не будет.
    End,
}

fn upcoming(shared: &Shared, next: &mut u64) -> Upcoming {
    let track = shared.track();
    *next = (*next).max(track.first);
    let index = (*next - track.first) as usize;
    if index >= track.chunks.len() {
        if track.ended {
            return Upcoming::End;
        }
        drop(shared.news.wait_timeout(track, Duration::from_millis(50)));
        return Upcoming::Wait;
    }
    let chunk = track.chunks[index].clone();
    if chunk.run.get().is_none() {
        if chunk.begun.elapsed() >= PATIENCE && shared.ready() {
            let _ = chunk.run.set(Instant::now() + LEAD);
        } else {
            drop(shared.news.wait_timeout(track, Duration::from_millis(10)));
            return Upcoming::Wait;
        }
    }
    match chunk.run.get().copied() {
        Some(start) => Upcoming::Sound(chunk, start),
        None => Upcoming::Wait,
    }
}

/// Отдать кусок так, чтобы он прозвучал в `due`: рано — добавить тишины, поздно — пропустить начало.
fn send(device: &mut Device, data: &[u8], due: Instant, format: Format) -> io::Result<()> {
    let next = device.next(format);
    if due > next + SLACK {
        device.silence(due - next, format)?;
    }
    let late = next.saturating_duration_since(due);
    let skip = if late > SLACK { format.bytes(late).min(data.len()) } else { 0 };
    device.write(&data[skip..], format)
}

fn finish(device: Option<Device>, format: Format) {
    // Короткий сигнал мог не набрать запаса: добавляем тишины, чтобы он прозвучал.
    if let Some(mut device) = device {
        let _ = device.silence(PRIMED, format);
        thread::sleep(device.cursor.map_or(PRIMED, |at| at.saturating_duration_since(Instant::now())));
    }
}
