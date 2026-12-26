// SPDX-License-Identifier: GPL-3.0-or-later

//! Подмена устройства ALSA `bluealsa`, на которое играет ядро. Ядро умеет выводить звук только на одну
//! колонку и обрывает музыку, если она пропала. Поэтому мы просим ALSA отдавать звук процессу `tee`:
//! он играет на всех нужных колонках, а при пропаже переводит музыку на Станцию.
//! Файлы Станции не меняются: поверх настройки монтируется наша копия, и после перезагрузки её нет.

use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{process::Command, time::timeout};

/// Настоящее устройство под подменой. Через него раздача играет на остальные колонки.
pub const DIRECT: &str = "bluealsa_direct";
const HEAD: &str = "pcm.bluealsa {";
const COPY: &str = "bluealsa.conf";
/// Маршрут раздачи: его пишет плагин и читает `tee`.
pub const ROUTE: &str = "outputs.json";

fn find() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("BT_SPEAKERS_ALSA_CONF") {
        return Some(path.into());
    }
    let dirs = ["/etc/alsa/conf.d", "/usr/share/alsa/alsa.conf.d"];
    let files = dirs.iter().filter_map(|d| fs::read_dir(d).ok()).flatten().flatten().map(|e| e.path());
    files.filter(|p| fs::read_to_string(p).is_ok_and(|t| t.contains(HEAD))).min()
}

/// Настройка Станции, в которой `bluealsa` отдаёт музыку и голос команде `tee`. Микрофон гарнитуры
/// (профиль sco) по-прежнему идёт напрямую. Если плагина уже нет, `aplay` играет на одну колонку, как раньше.
fn render(original: &str, exe: &str, route: &str) -> Option<String> {
    // Пути попадут внутрь команды оболочки и строки ALSA.
    let plain = |s: &str| s.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b));
    if !plain(exe) || !plain(route) || original.matches(HEAD).count() != 1 {
        return None;
    }
    // Параметры устройства (DEV, PROFILE и прочие) у версий BlueALSA разные, поэтому берём их как есть.
    let args = original.split_once(HEAD)?.1.split_once("\n\ttype ")?.0;
    if !args.contains("@args.DEV") || !args.contains("@args.PROFILE") {
        return None;
    }
    let real = original.replacen(HEAD, &format!("pcm.{DIRECT} {{"), 1);
    let given = "\t@args [ DEV ]\n\t@args.DEV { type string }";
    Some(format!(
        "{real}
# Плагин bt-speakers: звук сразу на несколько колонок.
pcm.bt_speakers_a2dp {{
{given}
\ttype null
}}
pcm.bt_speakers_sco {{
{given}
\ttype plug
\tslave.pcm {{ @func concat strings [ \"{DIRECT}:DEV=\" $DEV \",PROFILE=sco\" ] }}
}}
{HEAD}{args}
\ttype file
\tslave.pcm {{ @func concat strings [ \"bt_speakers_\" $PROFILE \":DEV=\" $DEV ] }}
\tfile {{
\t\t@func concat
\t\tstrings [
\t\t\t\"|if [ -x {exe} ]; then exec {exe} tee {route} \" $DEV \" \" $PROFILE \" %r %c %f; \"
\t\t\t\"else exec aplay -q -D {DIRECT}:DEV=\" $DEV \",PROFILE=\" $PROFILE \" -t raw -r %r -c %c -f %f; fi\"
\t\t]
\t}}
\tformat raw
}}
"
    ))
}

async fn system(command: &str, args: &[&str]) -> Result<(), String> {
    let mut child = Command::new("/bin/sh");
    child.arg("-c").arg(format!("exec {command} \"$@\"")).arg(command).args(args);
    child.env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin").kill_on_drop(true);
    match timeout(Duration::from_secs(3), child.output()).await {
        Ok(Ok(out)) if out.status.success() => Ok(()),
        Ok(Ok(out)) => Err(format!("{command}: {}", String::from_utf8_lossy(&out.stderr).trim())),
        Ok(Err(e)) => Err(format!("{command}: {e}")),
        Err(_) => Err(format!("{command}: timeout")),
    }
}

fn mounted(conf: &Path) -> bool {
    fs::read_to_string(conf).is_ok_and(|t| t.contains(&format!("pcm.{DIRECT} {{")))
}

/// Включить раздачу. Повторный вызов ничего не меняет.
pub async fn enable() -> Result<(), String> {
    let failed = |e: String| {
        eprintln!("bt-speakers: раздача звука: {e}");
        "На этой Станции не получилось включить звук на нескольких колонках.".to_owned()
    };
    let conf = find().ok_or_else(|| failed("нет настройки pcm.bluealsa".into()))?;
    let here = std::env::current_dir().map_err(|e| failed(e.to_string()))?;
    let exe = std::env::current_exe().map_err(|e| failed(e.to_string()))?;
    let (exe, route) = (exe.to_string_lossy().into_owned(), here.join(ROUTE).to_string_lossy().into_owned());
    if mounted(&conf) {
        if fs::read_to_string(&conf).is_ok_and(|t| t.contains(&format!(" exec {exe} tee {route} "))) {
            return Ok(());
        }
        disable().await;
    }
    let original = fs::read_to_string(&conf).map_err(|e| failed(e.to_string()))?;
    let text = render(&original, &exe, &route).ok_or_else(|| failed("незнакомый вид настройки pcm.bluealsa".into()))?;
    fs::write(COPY, text).map_err(|e| failed(e.to_string()))?;
    let copy = here.join(COPY);
    system("mount", &["-o", "bind", &copy.to_string_lossy(), &conf.to_string_lossy()]).await.map_err(failed)
}

/// Вернуть настройку Станции.
pub async fn disable() {
    let Some(conf) = find() else { return };
    for _ in 0..3 {
        if !mounted(&conf) {
            return;
        }
        if let Err(e) = system("umount", &[&conf.to_string_lossy()]).await {
            eprintln!("bt-speakers: раздача звука: {e}");
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Сокращённая копия настройки со Станции Мини 2, на Миди такая же.
    const STATION: &str = include_str!("../tests/20-bluealsa.conf");

    #[test]
    fn keeps_the_real_device_under_another_name() {
        let text = render(STATION, "/data/opt/jarvisd/plugins/bt-speakers/bt-speakers", "/data/x/outputs.json").unwrap();
        assert_eq!(text.matches("pcm.bluealsa {").count(), 1);
        assert_eq!(text.matches("pcm.bluealsa_direct {").count(), 1);
        assert_eq!(text.matches("@args.SOFTVOL {").count(), 2);
        assert_eq!(text.matches("type bluealsa\n").count(), STATION.matches("type bluealsa\n").count());
        assert_eq!(text.matches('{').count(), text.matches('}').count());
        // Уже подменённую настройку второй раз не оборачиваем, чужие пути в команду не пускаем.
        assert!(render(STATION, "/data/a b", "/x").is_none());
        assert!(render(STATION, "/data/$(id)", "/x").is_none());
        assert!(render("pcm.other {}", "/a", "/x").is_none());
    }
}
