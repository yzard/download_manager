//! Standalone CLI wrapper for checking or running the official Xunlei browser login.
//! Never prints captured credentials or cookies.
use download_manager_browser::{
    Profile, Result, SITE, State, check, chrome, ensure_and_capture, login_and_capture,
};
use std::{env, path::Path, process::ExitCode};

async fn run() -> Result<(State, bool)> {
    let mut args = env::args().skip(1);
    let mode = args.next();
    if !matches!(mode.as_deref(), Some("login" | "check" | "ensure")) || args.next().is_some() {
        return Err("用法：download-manager-browser login | check | ensure");
    }
    let exe = chrome()?;
    let profile = Profile::open(Path::new(&env::var_os("HOME").ok_or("缺少 HOME")?))?;
    match mode.as_deref() {
        Some("check") => Ok((check(&exe, &profile, SITE).await?, false)),
        Some("login") => {
            let outcome = login_and_capture(&exe, &profile, SITE).await?;
            Ok((outcome.state, outcome.credentials.is_some()))
        }
        Some("ensure") => {
            let outcome = ensure_and_capture(&exe, &profile, SITE).await?;
            Ok((outcome.state, outcome.credentials.is_some()))
        }
        _ => unreachable!(),
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match run().await {
        Ok((State::DriveVisible, true)) => {
            println!(
                "浏览器可见迅雷云盘，已捕获网页会话结构（未输出凭据）。请使用 download_manager xunlei-web-login 导入并验证续期。"
            );
            ExitCode::SUCCESS
        }
        Ok((State::DriveVisible, false)) => {
            println!("浏览器可见迅雷云盘。下载器授权状态请单独查看。");
            ExitCode::SUCCESS
        }
        Ok((State::LoginRequired, _)) => {
            println!("迅雷网页需要登录。");
            ExitCode::from(2)
        }
        Ok((State::Unknown, _)) => {
            println!("无法确认迅雷网页登录状态。");
            ExitCode::from(3)
        }
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
#[path = "../../../../../tests/backend/plugins/xunlei/browser/main.rs"]
mod tests;
