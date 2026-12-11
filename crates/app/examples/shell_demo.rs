//! Run normally for an interactive tray, or pass --self-test for a bounded smoke test.
#[path = "../src/shell.rs"]
mod shell;

use std::ptr::null_mut;
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use loopcast_core::settings::HotkeySettings;
use shell::{HotkeyEvent, Hotkeys, Instance, Tray, TrayEvent, TrayState};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

fn pump() -> bool {
    let mut msg = MSG::default();
    unsafe {
        while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
            if msg.message == WM_QUIT {
                return false;
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    true
}

fn tap(key: u16) -> Result<()> {
    let inputs = [0, KEYEVENTF_KEYUP].map(|dw_flags| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: key,
                dwFlags: dw_flags,
                ..Default::default()
            },
        },
    });
    ensure!(
        unsafe { SendInput(2, inputs.as_ptr(), std::mem::size_of::<INPUT>() as i32) } == 2,
        "无法发送测试按键：{}",
        std::io::Error::last_os_error()
    );
    Ok(())
}

fn receive<T>(rx: &mut futures::channel::mpsc::UnboundedReceiver<T>) -> Result<T> {
    let until = Instant::now() + Duration::from_secs(3);
    while Instant::now() < until && pump() {
        if let Ok(event) = rx.try_recv() {
            return Ok(event);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    anyhow::bail!("等待事件超时")
}

fn main() -> Result<()> {
    // SAFETY: no threads have been started yet.
    unsafe { loopcast_core::clear_proxy_env() };
    loopcast_core::sources::enable_dpi_awareness();
    let mode = std::env::args().nth(1).unwrap_or_default();
    let Instance::Primary { mut activations } = shell::single_instance()? else {
        println!("已通知主实例");
        ensure!(mode != "--self-test", "请先关闭其他实例");
        return Ok(());
    };
    ensure!(mode != "--activate", "未找到主实例");
    shell::init_logging();
    let (mut tray, mut menu) = Tray::new()?;
    let mut state = TrayState {
        in_room: true,
        room: "托盘测试".into(),
        ..Default::default()
    };
    tray.set_state(&state);
    let mut bindings = HotkeySettings {
        toggle_mute: Some("F14".into()),
        toggle_deafen: Some("F15".into()),
        push_to_talk: Some("F13".into()),
    };
    let (mut hotkeys, mut keys) = Hotkeys::new(&bindings)?;
    if mode == "--self-test" {
        let child = std::process::Command::new(std::env::current_exe()?)
            .arg("--activate")
            .status()?;
        ensure!(child.success(), "子进程未识别主实例");
        receive(&mut activations)?;
        for key in [VK_F13, VK_F16] {
            if key == VK_F16 {
                bindings.push_to_talk = Some("F16".into());
                hotkeys.update(&bindings)?;
            }
            tap(key)?;
            ensure!(receive(&mut keys)? == HotkeyEvent::PushToTalk(true), "缺少按键按下事件");
            ensure!(
                receive(&mut keys)? == HotkeyEvent::PushToTalk(false),
                "缺少按键松开事件"
            );
        }
        for (key, expected) in [(VK_F14, HotkeyEvent::ToggleMute), (VK_F15, HotkeyEvent::ToggleDeafen)] {
            tap(key)?;
            ensure!(receive(&mut keys)? == expected, "切换快捷键事件错误");
        }
        log::info!("自检通过");
        println!("自检通过：已创建托盘，主实例收到唤醒，按键说话在重新绑定前后均收到按下和松开，静音及闭麦各触发一次");
        return Ok(());
    }
    println!("F13 按键说话，F14 静音，F15 闭麦。右键托盘可退出。");
    while pump() {
        while let Ok(()) = activations.try_recv() {
            println!("主窗口已收到唤醒请求");
        }
        while let Ok(event) = menu.try_recv() {
            match event {
                TrayEvent::Quit => return Ok(()),
                TrayEvent::ShowWindow => println!("显示主窗口"),
                TrayEvent::ToggleMute => state.muted = !state.muted,
                TrayEvent::ToggleDeafen => state.deafened = !state.deafened,
                TrayEvent::Leave => state = TrayState::default(),
            }
            tray.set_state(&state);
        }
        while let Ok(event) = keys.try_recv() {
            match event {
                HotkeyEvent::ToggleMute => state.muted = !state.muted,
                HotkeyEvent::ToggleDeafen => state.deafened = !state.deafened,
                HotkeyEvent::PushToTalk(true) => println!("按下说话键"),
                HotkeyEvent::PushToTalk(false) => println!("松开说话键"),
            }
            tray.set_state(&state);
        }
        std::thread::sleep(Duration::from_millis(12));
    }
    Ok(())
}
