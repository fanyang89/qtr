use std::{fs, process::Command};

#[test]
fn installs_only_requested_skills_and_preserves_edits() {
    let home = std::env::temp_dir().join(format!("qtr-skill-{}", uuid::Uuid::new_v4()));
    let install = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_qtr"))
            .args(["skill", "install"])
            .args(args)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env_remove("CLAUDE_CONFIG_DIR")
            .output()
            .unwrap()
    };
    let missing = install(&[]);
    assert_eq!(missing.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&missing.stderr).contains("opencode"));
    assert!(!install(&["opencode", "unknown"]).status.success());
    assert!(!home.exists());

    let open = home.join("config/opencode/skills/qtr-lab/SKILL.md");
    let claude = home.join(".claude/skills/qtr-lab/SKILL.md");
    let codex = home.join(".agents/skills/qtr-lab/SKILL.md");
    assert!(install(&["opencode"]).status.success());
    assert!(open.is_file());
    assert!(!claude.exists() && !codex.exists());
    assert!(install(&["all"]).status.success());
    for path in [&open, &claude, &codex] {
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            include_str!("../skills/qtr-lab/SKILL.md")
        );
    }
    fs::write(&open, "local edits").unwrap();
    assert!(!install(&["opencode"]).status.success());
    assert_eq!(fs::read_to_string(open).unwrap(), "local edits");
    fs::remove_dir_all(home).unwrap();
}
