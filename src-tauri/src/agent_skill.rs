use serde::Serialize;
use std::{
    env, fs,
    path::{Path, PathBuf},
};

const SKILL_FILES: [(&str, &str); 3] = [
    (
        "SKILL.md",
        include_str!("../../.agents/skills/vnt-remote-control/SKILL.md"),
    ),
    (
        "agents/openai.yaml",
        include_str!("../../.agents/skills/vnt-remote-control/agents/openai.yaml"),
    ),
    (
        "scripts/vnt-agent.mjs",
        include_str!("../../.agents/skills/vnt-remote-control/scripts/vnt-agent.mjs"),
    ),
];

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillStatus {
    pub installed: bool,
    pub directory: String,
}

pub fn status() -> Result<SkillStatus, String> {
    let directory = skill_directory()?;
    Ok(SkillStatus {
        installed: is_installed_at(&directory),
        directory: directory.to_string_lossy().into_owned(),
    })
}

pub fn set_installed(enabled: bool) -> Result<SkillStatus, String> {
    let directory = skill_directory()?;
    if enabled {
        install_at(&directory)?;
    } else {
        uninstall_at(&directory)?;
    }
    Ok(SkillStatus {
        installed: is_installed_at(&directory),
        directory: directory.to_string_lossy().into_owned(),
    })
}

fn skill_directory() -> Result<PathBuf, String> {
    let codex_home = env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(user_home)
        .ok_or_else(|| "无法确定当前用户的 Codex 目录".to_string())?;
    Ok(codex_home.join("skills").join("vnt-remote-control"))
}

fn user_home() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        env::var_os("USERPROFILE")
            .or_else(|| env::var_os("HOME"))
            .map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        env::var_os("HOME").map(PathBuf::from)
    }
}

fn is_installed_at(directory: &Path) -> bool {
    SKILL_FILES.iter().all(|(relative, _)| {
        fs::symlink_metadata(directory.join(relative))
            .is_ok_and(|metadata| metadata.file_type().is_file())
    })
}

fn install_at(directory: &Path) -> Result<(), String> {
    ensure_directory(directory)?;
    for (relative, contents) in SKILL_FILES {
        let destination = directory.join(relative);
        if let Some(parent) = destination.parent() {
            ensure_directory(parent)?;
        }
        match fs::symlink_metadata(&destination) {
            Ok(metadata) if metadata.file_type().is_dir() => {
                return Err(format!(
                    "Skill 文件目标是目录，拒绝覆盖：{}",
                    destination.display()
                ));
            }
            Ok(_) => fs::remove_file(&destination).map_err(|error| {
                format!("无法替换 Skill 文件 {}：{error}", destination.display())
            })?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "无法检查 Skill 文件 {}：{error}",
                    destination.display()
                ));
            }
        }
        fs::write(&destination, contents)
            .map_err(|error| format!("无法安装 Skill 文件 {}：{error}", destination.display()))?;
    }
    Ok(())
}

fn uninstall_at(directory: &Path) -> Result<(), String> {
    match fs::symlink_metadata(directory) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(format!(
                "Skill 安装目录是符号链接，拒绝卸载：{}",
                directory.display()
            ));
        }
        Ok(metadata) if !metadata.file_type().is_dir() => {
            return Err(format!("Skill 安装路径不是目录：{}", directory.display()));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format!(
                "无法检查 Skill 安装目录 {}：{error}",
                directory.display()
            ));
        }
    }

    for (relative, expected) in SKILL_FILES {
        let destination = directory.join(relative);
        let Some(parent) = destination.parent() else {
            continue;
        };
        reject_symlink(parent)?;
        match fs::symlink_metadata(&destination) {
            Ok(metadata) if metadata.file_type().is_dir() => {
                return Err(format!(
                    "Skill 文件目标是目录，拒绝卸载：{}",
                    destination.display()
                ));
            }
            Ok(metadata) if metadata.file_type().is_file() => {
                let contents = fs::read_to_string(&destination).map_err(|error| {
                    format!("无法检查 Skill 文件 {}：{error}", destination.display())
                })?;
                if contents == expected {
                    fs::remove_file(&destination).map_err(|error| {
                        format!("无法移除 Skill 文件 {}：{error}", destination.display())
                    })?;
                }
            }
            Ok(_) => {
                return Err(format!(
                    "Skill 文件类型不受支持，拒绝卸载：{}",
                    destination.display()
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "无法检查 Skill 文件 {}：{error}",
                    destination.display()
                ));
            }
        }
    }

    remove_empty_directory(&directory.join("agents"))?;
    remove_empty_directory(&directory.join("scripts"))?;
    remove_empty_directory(directory)?;
    Ok(())
}

fn ensure_directory(directory: &Path) -> Result<(), String> {
    fs::create_dir_all(directory)
        .map_err(|error| format!("无法创建 Skill 目录 {}：{error}", directory.display()))?;
    reject_symlink(directory)
}

fn reject_symlink(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(format!(
            "Skill 路径包含符号链接，拒绝访问：{}",
            path.display()
        )),
        Ok(metadata) if !metadata.file_type().is_dir() => {
            Err(format!("Skill 路径不是目录：{}", path.display()))
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("无法检查 Skill 目录 {}：{error}", path.display())),
    }
}

fn remove_empty_directory(directory: &Path) -> Result<(), String> {
    match fs::remove_dir(directory) {
        Ok(()) => Ok(()),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
            ) =>
        {
            Ok(())
        }
        Err(error) => Err(format!(
            "无法清理空 Skill 目录 {}：{error}",
            directory.display()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_and_uninstall_only_managed_files() {
        let temporary = tempfile::tempdir().unwrap();
        let directory = temporary.path().join("skills/vnt-remote-control");
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("custom.md"), "keep this file").unwrap();

        install_at(&directory).unwrap();

        assert!(is_installed_at(&directory));
        for (relative, expected) in SKILL_FILES {
            assert_eq!(
                fs::read_to_string(directory.join(relative)).unwrap(),
                expected
            );
        }

        uninstall_at(&directory).unwrap();

        assert!(!is_installed_at(&directory));
        assert_eq!(
            fs::read_to_string(directory.join("custom.md")).unwrap(),
            "keep this file"
        );
    }

    #[test]
    fn uninstall_preserves_skill_files_changed_by_the_user() {
        let temporary = tempfile::tempdir().unwrap();
        let directory = temporary.path().join("skills/vnt-remote-control");

        install_at(&directory).unwrap();
        let customized = directory.join("SKILL.md");
        fs::write(&customized, "customized by the user").unwrap();

        uninstall_at(&directory).unwrap();

        assert_eq!(
            fs::read_to_string(customized).unwrap(),
            "customized by the user"
        );
        assert!(!directory.join("agents/openai.yaml").exists());
        assert!(!directory.join("scripts/vnt-agent.mjs").exists());
        assert!(!directory.join("agents").exists());
        assert!(!directory.join("scripts").exists());
    }

    #[cfg(unix)]
    #[test]
    fn uninstall_refuses_a_symlink_skill_directory() {
        use std::os::unix::fs::symlink;

        let temporary = tempfile::tempdir().unwrap();
        let protected = temporary.path().join("protected");
        fs::create_dir_all(&protected).unwrap();
        let custom_file = protected.join("custom.md");
        fs::write(&custom_file, "keep this file").unwrap();
        let directory = temporary.path().join("skills/vnt-remote-control");
        fs::create_dir_all(directory.parent().unwrap()).unwrap();
        symlink(&protected, &directory).unwrap();

        assert!(uninstall_at(&directory).is_err());
        assert_eq!(fs::read_to_string(custom_file).unwrap(), "keep this file");
    }
}
