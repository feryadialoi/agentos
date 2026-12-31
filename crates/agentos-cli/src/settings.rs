//! What `/config` changes: a few settings in the configuration file of the
//! person, `~/.config/agentos/agentos.jsonc`. The rest of the file stays as
//! it was written, comments included.

use std::path::Path;

use agentos::Config;
use agentos::auto_mode::Mode;
use agentos::config::{MascotColor, PermissionCards, ToolCallView};
use anyhow::{Context as _, Result, anyhow};
use jsonc_parser::ParseOptions;
use jsonc_parser::cst::{CstInputValue, CstObject, CstRootNode};

use crate::config_resolve::ResolvedConfig;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Setting {
    /// What the agent calls the person.
    UserNickname,
    /// What the person calls the agent.
    AgentNickname,
    /// The model a new session starts with.
    Model,
    /// The colors of the terminal chat.
    Theme,
    /// How much of each tool call shows there.
    ToolCalls,
    /// Whether auto mode decides in a chat, or the person does.
    Permissions,
    /// How it asks there before a tool runs.
    PermissionCards,
    /// The color of the dragon there.
    MascotColor,
}

impl Setting {
    /// It is typed, not chosen from a list.
    pub fn is_typed(self) -> bool {
        matches!(self, Self::UserNickname | Self::AgentNickname)
    }

    /// It is one of a few words, each of which says what it does.
    pub fn is_listed(self) -> bool {
        matches!(
            self,
            Self::ToolCalls | Self::Permissions | Self::PermissionCards | Self::MascotColor
        )
    }
}

/// The settings as they count in one folder, the file of the project
/// included.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    pub user_nickname: Option<String>,
    pub agent_nickname: Option<String>,
    pub model: Option<String>,
    pub theme: Option<String>,
    pub tool_calls: ToolCallView,
    pub permissions: Mode,
    pub permission_cards: PermissionCards,
    pub mascot_color: MascotColor,
    /// The file they are saved in, as it is shown.
    pub file: String,
}

impl Settings {
    pub fn read(folder: &Path) -> Result<Self> {
        let folder = Some(folder.to_owned());
        let resolved = ResolvedConfig::resolve(folder, None, None, false, false)
            .map_err(|error| anyhow!(error))?;
        Ok(Self {
            permissions: resolved.chat_mode(),
            user_nickname: resolved.user_nickname,
            agent_nickname: Some(resolved.agent_name),
            model: resolved.model,
            theme: resolved.theme,
            tool_calls: resolved.tool_calls,
            permission_cards: resolved.permission_cards,
            mascot_color: resolved.mascot_color,
            file: Config::user_file().map_or_else(String::new, |f| crate::tui::home_relative(&f)),
        })
    }

    pub fn get(&self, setting: Setting) -> Option<&str> {
        match setting {
            Setting::UserNickname => self.user_nickname.as_deref(),
            Setting::AgentNickname => self.agent_nickname.as_deref(),
            Setting::Model => self.model.as_deref(),
            Setting::Theme => self.theme.as_deref(),
            Setting::ToolCalls => Some(self.tool_calls.as_str()),
            Setting::Permissions => Some(self.permissions.as_str()),
            Setting::PermissionCards => Some(self.permission_cards.as_str()),
            Setting::MascotColor => Some(self.mascot_color.as_str()),
        }
    }
}

/// Writes one setting to the file of the person; `None` takes it out.
pub fn save(setting: Setting, value: Option<&str>) -> Result<()> {
    let file = Config::user_file().context("HOME is not set, so there is no place for it")?;
    save_in(&file, setting, value)
}

fn save_in(file: &Path, setting: Setting, value: Option<&str>) -> Result<()> {
    // Behind a link the file it leads to is written, the link stays.
    let file = file.canonicalize().unwrap_or_else(|_| file.to_owned());
    let old = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            "// AgentOS configuration for every project (comments are allowed).\n{}\n".into()
        }
        Err(error) => return Err(error).with_context(|| format!("reading {}", file.display())),
    };
    let new = changed(&old, setting, value).with_context(|| file.display().to_string())?;
    let folder = file.parent().context("the configuration has no folder")?;
    std::fs::create_dir_all(folder).with_context(|| format!("creating {}", folder.display()))?;
    // Written beside it and moved, so that it is never half there. It can
    // hold keys: nobody else may read it, not even before the move.
    let part = folder.join(format!(".agentos.jsonc.{}", std::process::id()));
    let written = write_private(&part, &new)
        .and_then(|()| match std::fs::metadata(&file) {
            Ok(before) => std::fs::set_permissions(&part, before.permissions()),
            Err(_) => Ok(()),
        })
        .and_then(|()| std::fs::rename(&part, &file));
    if written.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    written.with_context(|| format!("writing {}", file.display()))
}

pub fn write_private(file: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(file)?.write_all(text.as_bytes())
}

/// `text` with the setting changed and nothing else.
fn changed(text: &str, setting: Setting, value: Option<&str>) -> Result<String> {
    let root = CstRootNode::parse(text, &ParseOptions::default())
        .map_err(|error| anyhow!("it cannot be read: {error}"))?;
    let top = root
        .object_value_or_create()
        .context("it is not an object")?;
    match setting {
        Setting::UserNickname => put(&section(&top, "user")?, "nickname", value),
        Setting::AgentNickname => put(&section(&top, "agent")?, "nickname", value),
        Setting::Theme => put(&top, "theme", value),
        Setting::ToolCalls => put(&top, "toolCalls", value),
        Setting::Permissions => put(&section(&top, "permissions")?, "mode", value),
        Setting::PermissionCards => put(&top, "permissionCards", value),
        Setting::MascotColor => put(&top, "mascotColor", value),
        // It can be a section of its own too.
        Setting::Model => match top.object_value("model") {
            Some(model) => put(&model, "name", value),
            None => put(&top, "model", value),
        },
    }
    let new = root.to_string();
    // What cannot be loaded again would stop every later start.
    json5::from_str::<Config>(&new).map_err(|error| anyhow!("it would not load: {error}"))?;
    Ok(new)
}

fn section(top: &CstObject, name: &str) -> Result<CstObject> {
    top.object_value_or_create(name)
        .with_context(|| format!("{name:?} in it is not an object"))
}

fn put(section: &CstObject, name: &str, value: Option<&str>) {
    let text = value.map(|value| CstInputValue::String(value.to_owned()));
    match (section.get(name), text) {
        (Some(found), Some(text)) => found.set_value(text),
        (Some(found), None) => found.remove(),
        (None, Some(text)) => {
            section.append(name, text);
        }
        (None, None) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = r#"// mine
{
  // the good one
  "model": "a/b",
  "agent": { "maxTurns": 9 }, // enough
}
"#;

    #[test]
    fn a_change_keeps_the_rest_of_the_file() {
        // `maxTurns` is not a name the configuration knows.
        let file = FILE.replace("maxTurns", "max_turns");
        let named = changed(&file, Setting::UserNickname, Some("Aloi \"A\"")).unwrap();
        let named = changed(&named, Setting::AgentNickname, Some("智能")).unwrap();
        let named = changed(&named, Setting::Model, Some("c/d")).unwrap();
        let named = changed(&named, Setting::ToolCalls, Some("collapsed")).unwrap();
        let named = changed(&named, Setting::PermissionCards, Some("letters")).unwrap();
        let named = changed(&named, Setting::Permissions, Some("ask")).unwrap();
        // Every name in the list is one that loads.
        for color in MascotColor::ALL {
            let named = changed(&named, Setting::MascotColor, Some(color.as_str())).unwrap();
            let config: Config = json5::from_str(&named).unwrap();
            assert_eq!(config.mascot_color, Some(color));
        }
        for kept in [
            "// mine",
            "// the good one",
            "\"max_turns\": 9",
            "// enough",
        ] {
            assert!(named.contains(kept), "{named}");
        }
        let config: Config = json5::from_str(&named).unwrap();
        assert_eq!(config.model_name().as_deref(), Some("c/d"));
        assert_eq!(config.tool_calls, Some(ToolCallView::Collapsed));
        assert_eq!(config.permission_cards, Some(PermissionCards::Letters));
        assert_eq!(config.permissions.unwrap().mode, Some(Mode::Ask));
        assert_eq!(config.user.unwrap().nickname.unwrap(), "Aloi \"A\"");
        assert_eq!(config.agent.unwrap().nickname.unwrap(), "智能");

        let without = changed(&named, Setting::UserNickname, None).unwrap();
        let config: Config = json5::from_str(&without).unwrap();
        assert_eq!(config.user.unwrap().nickname, None);
    }

    #[test]
    fn a_file_that_does_not_load_is_left_alone() {
        assert!(changed("{ \"model\": ", Setting::Model, Some("a/b")).is_err());
        assert!(changed(FILE, Setting::Model, Some("a/b")).is_err());
        assert!(changed("[]", Setting::Model, Some("a/b")).is_err());
    }

    #[test]
    fn the_file_is_made_when_there_is_none_and_only_its_owner_reads_it() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("agentos/agentos.jsonc");
        save_in(&file, Setting::UserNickname, Some("Aloi")).unwrap();
        save_in(&file, Setting::Model, Some("a/b")).unwrap();
        let config: Config = json5::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(config.user.unwrap().nickname.unwrap(), "Aloi");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = file.metadata().unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert_eq!(
            std::fs::read_dir(file.parent().unwrap()).unwrap().count(),
            1
        );
    }
}
