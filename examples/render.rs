//! Run with cargo run --release --example render -- typing
#![allow(dead_code)]
#[macro_use]
#[path = "../src/platform.rs"]
mod platform;
#[path = "../src/chat.rs"]
mod chat;
#[path = "../src/commands.rs"]
mod commands;
#[path = "../src/config.rs"]
mod config;
#[path = "../src/llm.rs"]
mod llm;
#[path = "../src/markdown.rs"]
mod markdown;
#[path = "../src/mcp/mod.rs"]
mod mcp;
#[path = "../src/memory.rs"]
mod memory;
#[path = "../src/session.rs"]
mod session;
#[path = "../src/skills.rs"]
mod skills;
#[path = "../src/storage.rs"]
mod storage;
#[path = "../src/team.rs"]
mod team;
#[path = "../src/tool_display.rs"]
mod tool_display;
#[path = "../src/usage.rs"]
mod usage;
#[path = "../src/view.rs"]
mod view;
#[cfg(windows)]
#[path = "../src/windows.rs"]
mod windows;
#[path = "../src/wizard/mod.rs"]
mod wizard;

use std::{hint::black_box, time::Instant};

fn main() {
    let scenario = std::env::args().nth(1).unwrap_or("typing".into());
    let mut chat = chat::Chat::default();
    for id in 0..10_000 {
        chat.messages
            .push(('●', format!("{id:05} {}", "Nexi agent code 123 ".repeat(4))));
    }
    if scenario == "long" {
        chat.messages.push(('●', "漢字 Rust 🦀 ".repeat(4096)));
    }
    let mut renderer = view::Renderer::default();
    let start = Instant::now();
    black_box(renderer.render(&mut chat, (120, 40)));
    let cold = start.elapsed();
    let frames = match scenario.as_str() {
        "long" => 200,
        "resize" => 100,
        "typing" | "scroll" => 10_000,
        _ => panic!("Expected typing, long, resize or scroll"),
    };
    let mut bytes = 0;
    let start = Instant::now();
    for i in 0..frames {
        let mut width = 120;
        match scenario.as_str() {
            "scroll" => {
                chat.input(if i % 200 < 100 { b"\x1b[A" } else { b"\x1b[B" });
            }
            "resize" => width -= (i + 1) % 2,
            _ => {
                chat.input(if i % 2 == 0 { b"x" } else { b"\x7f" });
            }
        }
        bytes += black_box(renderer.render(&mut chat, (width, 40))).len();
    }
    println!(
        "{scenario} cold={cold:?} steady={:?}/frame bytes/frame={}",
        start.elapsed() / frames as u32,
        bytes / frames
    );
}
