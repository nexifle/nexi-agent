use std::process::Command;
use unicode_width::UnicodeWidthStr;

#[test]
fn help_is_readable_without_a_terminal_or_configuration() {
    let home = tempfile::tempdir().unwrap();
    for prefix in [&[][..], &["mcp"][..]] {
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
        assert!(text.contains("Options:"));
        assert!(!text.contains(['\x1b', '\t']));
        for line in text.lines() {
            assert!(line.width() <= 80, "Overlong help line: {line}");
            assert_eq!(line, line.trim_end());
        }
    }
}
