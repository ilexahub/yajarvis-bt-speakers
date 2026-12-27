// SPDX-License-Identifier: GPL-3.0-or-later

//! Soloist — проигрыватель Spotify на Станции (github.com/Horohi/soloist-station-lite), если он установлен.
//! Он сам решает, кому достаются музыкальные просьбы к Алисе: ей (режим yandex) или Spotify (режим spotify).
//! Пользуемся только его собственными командами: `soloist mode …` и `control.sh`.

use std::{path::PathBuf, process::Stdio, time::Duration};
use tokio::{process::Command, time::timeout};

fn base() -> PathBuf {
    std::env::var("BT_SPEAKERS_SOLOIST").unwrap_or_else(|_| "/data/opt/soloist".into()).into()
}

pub fn installed() -> bool {
    base().join("scripts/control.sh").is_file()
}

/// Отдаёт ли Soloist музыкальные просьбы Алисе. None: он не установлен или режим ещё не выбирали.
pub fn leaves_to_alice() -> Option<bool> {
    let mode = std::fs::read_to_string(base().join("data/requests/mode_state")).ok()?;
    Some(mode.trim() == "yandex")
}

async fn run(script: &str, args: &[&str]) -> Result<(), String> {
    let mut command = Command::new("/bin/sh");
    command.arg(base().join(script)).args(args).env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin");
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true);
    match timeout(Duration::from_secs(8), command.status()).await {
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(Ok(status)) => Err(format!("Soloist: {script}: {status}")),
        Ok(Err(e)) => Err(format!("Soloist: {script}: {e}")),
        Err(_) => Err(format!("Soloist: {script}: не ответил")),
    }
}

/// Весь звук — Spotify: просьбы к Алисе достаются ему, и он продолжает играть.
pub async fn take_over() -> Result<(), String> {
    run("bin/soloist-cli", &["mode", "spotify"]).await?;
    run("scripts/control.sh", &["play"]).await
}

/// Spotify замолкает и больше не перехватывает просьбы к Алисе.
pub async fn step_back() -> Result<(), String> {
    run("bin/soloist-cli", &["mode", "yandex"]).await?;
    run("scripts/control.sh", &["pause"]).await
}
