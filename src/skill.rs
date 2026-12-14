use std::{env, fs, io::Write, path::Path};

use anyhow::{Context, Result, bail};

use crate::config::{SkillAgent, SkillCommand};

const SKILL: &str = include_str!("../skills/qtr-lab/SKILL.md");

pub fn run(SkillCommand::Install { agents }: SkillCommand) -> Result<()> {
    let home = env::home_dir().context("Cannot locate the user's home directory")?;
    let config = env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".config"));
    let claude = env::var_os("CLAUDE_CONFIG_DIR")
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".claude"));
    for (agent, root) in [
        (SkillAgent::Opencode, config.join("opencode")),
        (SkillAgent::Claude, claude),
        (SkillAgent::Codex, home.join(".agents")),
    ] {
        if agents.contains(&SkillAgent::All) || agents.contains(&agent) {
            let path = root.join("skills/qtr-lab/SKILL.md");
            install(&path).with_context(|| format!("Cannot install {}", path.display()))?;
            println!("Installed: {}", path.display());
        }
    }
    Ok(())
}

fn install(path: &Path) -> Result<()> {
    fs::create_dir_all(path.parent().unwrap())?;
    match fs::File::create_new(path) {
        Ok(mut file) => {
            if let Err(err) = file.write_all(SKILL.as_bytes()) {
                let _ = fs::remove_file(path);
                return Err(err.into());
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            if fs::read(path)? != SKILL.as_bytes() {
                bail!("Existing skill differs; move it aside before reinstalling");
            }
        }
        Err(err) => return Err(err.into()),
    }
    Ok(())
}
