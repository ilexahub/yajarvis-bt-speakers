// SPDX-License-Identifier: GPL-3.0-or-later

//! Громкость Станции: регулятор ALSA «Master». Его двигают и голос, и кнопки, и ползунок в панели,
//! но на звук, ушедший по Bluetooth, он не действует.

use std::{path::Path, time::Duration};
use tokio::{process::Command, time::timeout};

/// Метка ядра «прежняя громкость, приглушённая»: лежит, пока музыка Алисы убавлена на время разговора.
const DUCK: &str = "/tmp/jarvisd-duck-master";

/// Громкость Станции в процентах. None — узнать не удалось, тогда колонку не трогаем.
pub async fn station() -> Option<u8> {
    let bin = std::env::var("BT_SPEAKERS_AMIXER").ok().or_else(|| {
        let known = ["/system/workdir/bin/amixer", "/usr/bin/amixer", "/bin/amixer"];
        known.into_iter().find(|p| Path::new(p).is_file()).map(str::to_owned)
    })?;
    let mut amixer = Command::new(bin);
    // Без «-c 0» amixer разбирает весь конфиг ALSA и во время музыки думает больше двух секунд.
    amixer.args(["-c", "0", "sget", "Master"]).kill_on_drop(true);
    if Path::new("/system/vendor/quasar").is_dir() {
        let libs = "/system/vendor/quasar/libs:/system/vendor/quasar/lib:/system/vendor/lib:/usr/lib";
        amixer.env("LD_LIBRARY_PATH", libs);
    }
    let out = timeout(Duration::from_secs(3), amixer.output()).await.ok()?.ok()?;
    let now = parse(&String::from_utf8_lossy(&out.stdout))?;
    // Ответы Джарвиса тоже идут на колонку, поэтому приглушение на время разговора не повторяем.
    Some(before_duck(now, &std::fs::read_to_string(DUCK).unwrap_or_default()))
}

/// «Front Left: Playback 141 [55%] [-22.80dB] [on]»
fn parse(out: &str) -> Option<u8> {
    let percent: u8 = out.split_once('[')?.1.split_once("%]")?.0.trim().parse().ok()?;
    Some(if out.contains("[off]") { 0 } else { percent.min(100) })
}

fn before_duck(now: u8, marker: &str) -> u8 {
    let mut marker = marker.split_whitespace().filter_map(|v| v.parse::<u8>().ok());
    match (marker.next(), marker.next()) {
        (Some(before), Some(ducked)) if now.abs_diff(ducked) <= 1 => before.min(100),
        _ => now,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_station_volume() {
        // Живой вывод amixer: Станция Мини 2 и Станция Миди.
        let mini2 = "Simple mixer control 'Master',0\n  Capabilities: pvolume\n  Limits: Playback 0 - 255\n  Mono:\n  \
            Front Left: Playback 141 [55%] [-22.80dB]\n  Front Right: Playback 141 [55%] [-22.80dB]\n";
        let midi = "Simple mixer control 'Master',0\n  Capabilities: pvolume pvolume-joined\n  Mono: Playback 115 [45%]\n";
        assert_eq!(parse(mini2), Some(55));
        assert_eq!(parse(midi), Some(45));
        assert_eq!(parse("Mono: Playback 115 [45%] [-20.00dB] [off]"), Some(0));
        assert_eq!(parse("amixer: Unable to find simple control 'Master',0"), None);
    }

    #[test]
    fn ignores_ducking_during_a_conversation() {
        assert_eq!(before_duck(28, "55 28"), 55);
        // Громкость сменили посреди разговора: верим регулятору.
        assert_eq!(before_duck(40, "55 28"), 40);
        assert_eq!(before_duck(55, ""), 55);
    }
}
