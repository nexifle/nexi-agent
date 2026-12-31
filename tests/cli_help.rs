use std::process::Command;
use unicode_width::UnicodeWidthStr;

#[test]
fn help_is_readable_without_a_terminal_or_configuration() {
    let home = tempfile::tempdir().unwrap();
    for prefix in [
        &[][..],
        &["mcp"],
        &["ask"],
        &["config"],
        &["models"],
        &["resume"],
        &["sessions"],
        &["session"],
        &["session", "resume"],
    ] {
        let help = |flag: &str| {
            let result = Command::new(env!("CARGO_BIN_EXE_nexi"))
                .args(prefix)
                .arg(flag)
                .env("HOME", home.path())
                .env_remove("XDG_CONFIG_HOME")
                .current_dir(home.path())
                .output()
                .unwrap();
            assert!(result.status.success(), "{result:?}");
            assert!(result.stderr.is_empty(), "{result:?}");
            String::from_utf8(result.stdout).unwrap()
        };
        let text = help("--help");
        assert_eq!(text, help("-h"));
        assert!(text.contains("Usage:"));
        assert!(text.contains("Options:"), "{prefix:?}: {text}");
        assert!(!text.contains(['\x1b', '\t']));
        for line in text.lines() {
            assert!(line.width() <= 80, "Overlong help line: {line}");
            assert_eq!(line, line.trim_end());
        }
    }
}

fn command(home: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_nexi"))
        .args(args)
        .env("HOME", home)
        .env_remove("XDG_CONFIG_HOME")
        .current_dir(home)
        .output()
        .unwrap()
}

#[test]
fn version_does_not_read_configuration_or_create_sessions() {
    let home = tempfile::tempdir().unwrap();
    for flag in ["-v", "--version"] {
        let result = command(home.path(), &[flag]);
        assert!(result.status.success());
        assert_eq!(
            result.stdout,
            concat!("nexi ", env!("CARGO_PKG_VERSION"), "\n").as_bytes()
        );
        assert!(result.stderr.is_empty());
    }
    assert_eq!(home.path().read_dir().unwrap().count(), 0);
}

#[test]
fn preferences_and_models_preserve_provider_data_without_printing_secrets() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join(".config/nexi-agent/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    let provider = r#"[providers.demo]
api = "chat-completions"
base_url = "https://secret.example.org"
api_key = "sk-private" # keep this comment
models = ["a", "b"]
[providers.demo.settings.a.thinking]
efforts = ["low", "high"]
"#;
    std::fs::write(&config, provider).unwrap();
    let run = |args: &[&str], success: bool| {
        let result = command(home.path(), args);
        assert_eq!(result.status.success(), success, "{args:?}: {result:?}");
        for bytes in [&result.stdout, &result.stderr] {
            let output = String::from_utf8_lossy(bytes);
            assert!(!output.contains("sk-private") && !output.contains("secret.example.org"));
        }
        String::from_utf8(result.stdout).unwrap()
    };
    let models = run(&["models"], true);
    assert!(models.contains("demo/a") && models.contains("low, high"));
    run(&["config", "set", "default_model", "b"], true);
    assert_eq!(run(&["config", "get", "default_model"], true), "demo/b\n");
    run(&["config", "set", "scroll_lines", "8"], true);
    assert_eq!(run(&["config", "get", "scroll_lines"], true), "8\n");
    assert!(run(&["config", "list"], true).contains("scroll_lines = 8"));
    for args in [
        &["config", "get", "providers.demo.api_key"][..],
        &["config", "set", "scroll_lines", "0"],
        &["config", "unset", "session_memory"],
        &["config", "set", "default_model", "missing"],
    ] {
        run(args, false);
    }
    run(&["config", "unset", "scroll_lines"], true);
    run(&["config", "unset", "default_model"], true);
    assert_eq!(run(&["config", "get", "scroll_lines"], true), "3\n");
    assert_eq!(
        std::fs::read_to_string(&config).unwrap().trim(),
        provider.trim()
    );
    std::fs::write(&config, "api_key = 'sk-private").unwrap();
    run(&["config", "list"], false);
    run(&["models"], false);
    run(&["--model", "demo/a"], false);
    assert!(!home.path().join(".nexi-agent/sessions").exists());
}
