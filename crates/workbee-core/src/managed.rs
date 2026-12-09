//! Magpie's managed directory: the instructions and skills its Library keeps for WorkBee.
//!
//! Magpie's Library is the one writer of `~/.config/workbee/managed/`. It places
//! `AGENTS.md` (shared instructions), `skills/` (the skills the user ticked for WorkBee, each one
//! usually a symbolic link into Magpie's own library) and `mcp.json` (read elsewhere). WorkBee only
//! ever reads that directory, so an uninstalled or never-connected Magpie leaves a configuration
//! that behaves exactly as before.
//!
//! Everything here is deliberately tolerant: a missing directory, a missing `AGENTS.md` and a
//! dangling skill link are normal states of a machine where Magpie was never installed, and none
//! of them may fail a session.
//!
//! The managed `AGENTS.md` and `.workbee/RULES.md` are budgeted separately: each one gets its
//! own `rules_max_tokens` ceiling and is truncated on its own. Their limits are not a shared
//! pool, so a frozen prefix can hold up to two budgets' worth of instructions; neither file
//! displaces the other.

use std::path::{Path, PathBuf};

use crate::config::{EnvOverrides, expand_tilde};
use crate::error::CoreError;
use crate::llm_config::{LlmConfig, is_loopback_base_url};
use crate::prompt::{estimate_tokens, truncate_to_tokens};

/// Environment variable overriding the managed directory.
pub const ENV_WORKBEE_MANAGED_DIR: &str = "WORKBEE_MANAGED_DIR";

/// Name of the managed instruction file, appended to the frozen system prompt.
pub const MANAGED_AGENTS_FILE: &str = "AGENTS.md";

/// Name of the managed skills directory, prepended to `[rules] skill_dirs`.
pub const MANAGED_SKILLS_DIR: &str = "skills";

/// Opening comment Magpie puts around the text it writes into `AGENTS.md`.
const MAGPIE_MARKER_BEGIN: &str = "<!-- magpie:begin";

/// Closing comment Magpie puts around the text it writes into `AGENTS.md`.
const MAGPIE_MARKER_END: &str = "<!-- magpie:end";

/// Resolves the directory Magpie's Library writes.
///
/// Precedence:
/// 1. `WORKBEE_MANAGED_DIR`
/// 2. `managed/` next to the `WORKBEE_CONFIG` file, because an explicit configuration file keeps
///    everything belonging to it in its own tree
/// 3. `~/.config/workbee/managed/`
///
/// `None` when no home directory is known, which only happens in `env -i` style runs; the managed
/// features then simply stay off.
pub fn resolve_managed_dir(env: &EnvOverrides) -> Option<PathBuf> {
    if let Some(from_env) = &env.workbee_managed_dir {
        let expanded = expand_tilde(from_env, env.home_dir.as_deref());
        if !expanded.as_os_str().is_empty() {
            return Some(expanded);
        }
    }
    if let Some(config) = &env.workbee_config {
        let expanded = expand_tilde(config, env.home_dir.as_deref());
        if let Some(parent) = expanded
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            return Some(parent.join("managed"));
        }
    }
    env.home_dir
        .as_deref()
        .map(|home| home.join(".config").join("workbee").join("managed"))
}

/// Removes Magpie's own marker comments from managed instructions and nothing else.
///
/// The markers are bookkeeping between two Magpie runs, not instructions for the model, and their
/// wording may change between Magpie releases. Dropping them keeps the frozen prefix — and with it
/// the provider's cached prompt — identical across such a change, while every line the user or
/// Magpie actually wrote is preserved byte for byte.
pub fn strip_magpie_markers(text: &str) -> String {
    text.lines()
        .filter(|line| {
            let trimmed = line.trim_start();
            !(trimmed.starts_with(MAGPIE_MARKER_BEGIN) || trimmed.starts_with(MAGPIE_MARKER_END))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `AGENTS.md` written by Magpie's Library, truncated to the rules budget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedInstructions {
    /// File the text came from.
    pub path: PathBuf,
    /// Marker comments stripped, trailing blank lines trimmed.
    pub content: String,
    /// Bytes read from disk, before truncation (what `doctor` reports).
    pub bytes: u64,
    /// `true` when the file exceeded the budget and was cut.
    pub truncated: bool,
    /// Token estimate of [`Self::content`].
    pub estimated_tokens: usize,
}

impl ManagedInstructions {
    /// Warning for a file that had to be cut, or `None` when it fit.
    pub fn truncation_warning(&self, max_tokens: usize) -> Option<String> {
        self.truncated.then(|| {
            format!(
                "managed instructions {} exceeded {max_tokens} tokens and were truncated; \
                 shorten the Library instructions in Magpie",
                self.path.display()
            )
        })
    }
}

/// Reads `<managed>/AGENTS.md`, or `None` when there is nothing to append.
///
/// A missing directory, a missing file and a file that holds only markers all mean "no managed
/// instructions", because every one of them is a normal state of a machine without Magpie.
pub fn load_managed_instructions(
    managed_dir: Option<&Path>,
    max_tokens: usize,
) -> Result<Option<ManagedInstructions>, CoreError> {
    let Some(dir) = managed_dir else {
        return Ok(None);
    };
    let path = dir.join(MANAGED_AGENTS_FILE);
    if !path.is_file() {
        return Ok(None);
    }
    let raw = std::fs::read_to_string(&path).map_err(|source| CoreError::Io {
        path: path.clone(),
        source,
    })?;
    let bytes = raw.len() as u64;
    let stripped = strip_magpie_markers(&raw);
    let text = stripped.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let (content, truncated) = truncate_to_tokens(text, max_tokens);
    Ok(Some(ManagedInstructions {
        path,
        estimated_tokens: estimate_tokens(&content),
        content,
        bytes,
        truncated,
    }))
}

/// Names of the skills the managed skills directory offers.
///
/// Entries are followed through symbolic links, which is how Magpie places them: each skill is a
/// link into Magpie's own library. A dangling link is skipped instead of failing the listing, and
/// the link target is validated again when the skill is actually loaded.
pub fn managed_skill_names(managed_dir: Option<&Path>) -> Vec<String> {
    let Some(dir) = managed_dir else {
        return Vec::new();
    };
    let skills = dir.join(MANAGED_SKILLS_DIR);
    let Ok(entries) = std::fs::read_dir(&skills) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .filter(|entry| {
            let path = entry.path();
            path.join("SKILL.md").is_file()
                || (path.is_file() && path.extension().is_some_and(|ext| ext == "md"))
        })
        .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
        .collect();
    names.sort();
    names
}

/// The managed skills directory, when it exists, ready to be prepended to `[rules] skill_dirs`.
pub fn managed_skill_dir(managed_dir: Option<&Path>) -> Option<PathBuf> {
    let dir = managed_dir?.join(MANAGED_SKILLS_DIR);
    dir.is_dir().then_some(dir)
}

/// What the managed directory currently holds, for `doctor` and `config show`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ManagedReport {
    /// Resolved managed directory, when one could be resolved.
    pub root: Option<PathBuf>,
    /// `true` when the directory exists.
    pub exists: bool,
    /// Instructions file status: bytes on disk and whether it exceeds the budget.
    pub instructions: Option<ManagedInstructions>,
    /// Bytes of `AGENTS.md` even when it is empty or holds only markers.
    pub agents_md_bytes: Option<u64>,
    /// Skill names the managed skills directory offers.
    pub skills: Vec<String>,
}

impl ManagedReport {
    /// Renders the one-line summary `doctor` and `config show` print.
    pub fn describe(&self) -> String {
        let Some(root) = self.root.as_deref() else {
            return "no managed directory could be resolved (no home directory)".to_string();
        };
        if !self.exists {
            return format!(
                "{} does not exist (Magpie's Library has not written one); nothing is appended",
                root.display()
            );
        }
        let instructions = match self.agents_md_bytes {
            Some(bytes) => format!(
                "{MANAGED_AGENTS_FILE} {bytes} bytes{}",
                match &self.instructions {
                    Some(instructions) if instructions.truncated =>
                        format!(", truncated to {} tokens", instructions.estimated_tokens),
                    Some(instructions) => {
                        format!(", {} tokens", instructions.estimated_tokens)
                    }
                    None => ", empty".to_string(),
                }
            ),
            None => format!("no {MANAGED_AGENTS_FILE}"),
        };
        let skills = match self.skills.len() {
            0 => "no skills".to_string(),
            1 => "1 skill".to_string(),
            count => format!("{count} skills"),
        };
        format!(
            "{}: {instructions}, {skills}{}",
            root.display(),
            if self.skills.is_empty() {
                String::new()
            } else {
                format!(" ({})", self.skills.join(", "))
            }
        )
    }
}

/// Inspects the managed directory for diagnostics.
pub fn inspect_managed_dir(
    env: &EnvOverrides,
    max_tokens: usize,
) -> Result<ManagedReport, CoreError> {
    inspect_managed_dir_at(resolve_managed_dir(env), max_tokens)
}

/// Inspects an already-resolved managed directory for diagnostics.
pub fn inspect_managed_dir_at(
    root: Option<PathBuf>,
    max_tokens: usize,
) -> Result<ManagedReport, CoreError> {
    let Some(dir) = root.as_deref() else {
        return Ok(ManagedReport::default());
    };
    let exists = dir.is_dir();
    let agents_path = dir.join(MANAGED_AGENTS_FILE);
    let agents_md_bytes = std::fs::metadata(&agents_path).ok().map(|meta| meta.len());
    let instructions = load_managed_instructions(Some(dir), max_tokens)?;
    let skills = managed_skill_names(Some(dir));
    Ok(ManagedReport {
        root,
        exists,
        instructions,
        agents_md_bytes,
        skills,
    })
}

/// `[llm]` keys that look written by Magpie, for display only.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LlmOrigin {
    /// `[llm]` keys that carry a `# magpie` comment in the configuration file.
    pub annotated_keys: Vec<String>,
    /// `true` when `[llm] base_url` points at the local Magpie gateway.
    pub local_gateway: bool,
}

impl LlmOrigin {
    /// `true` when anything points at Magpie having written `[llm]`.
    pub fn any(&self) -> bool {
        !self.annotated_keys.is_empty() || self.local_gateway
    }

    /// Short, human-readable description of the evidence.
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        if !self.annotated_keys.is_empty() {
            parts.push(format!(
                "{} {} a `# magpie:` comment",
                self.annotated_keys.join(", "),
                if self.annotated_keys.len() == 1 {
                    "carries"
                } else {
                    "carry"
                }
            ));
        }
        if self.local_gateway {
            parts.push("base_url is the local Magpie gateway".to_string());
        }
        parts.join("; ")
    }
}

/// Detects whether `[llm]` looks written by Magpie.
///
/// The evidence is the `# magpie:` comment Magpie leaves above each field it writes, plus the
/// local gateway URL it points `base_url` at. Both are hints for a human reading `doctor`; nothing
/// in WorkBee behaves differently because of them.
pub fn llm_origin(
    config_path: Option<&Path>,
    llm: &LlmConfig,
    gateway_override: Option<&str>,
) -> LlmOrigin {
    let annotated_keys = config_path
        .and_then(|path| std::fs::read_to_string(path).ok())
        .map(|raw| magpie_annotated_llm_keys(&raw))
        .unwrap_or_default();
    let local_gateway = llm
        .base_url
        .as_deref()
        .is_some_and(|url| is_local_magpie_gateway(url, gateway_override));
    LlmOrigin {
        annotated_keys,
        local_gateway,
    }
}

/// `true` when `url` points at Magpie's local gateway: a loopback host on its default port, or
/// exactly the `override_url` an operator (or a test) named through `WORKBEE_MAGPIE_URL`.
///
/// The override exists because the gateway port is a Magpie implementation detail: a validated
/// override is treated as the same gateway even when it listens elsewhere.
pub fn is_local_magpie_gateway(url: &str, override_url: Option<&str>) -> bool {
    let trimmed = url.trim().trim_end_matches(['/']);
    if let Some(override_url) = override_url
        && trimmed == override_url.trim().trim_end_matches('/')
    {
        return true;
    }
    let Some((_, rest)) = trimmed.split_once("://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let (host, port) = match host_port.rsplit_once(':') {
        Some((host, port)) => (host.trim_matches(['[', ']']), port),
        None => (host_port, ""),
    };
    port == "3425" && (is_loopback_base_url(trimmed) || host.eq_ignore_ascii_case("localhost"))
}

/// Keys of `[llm]` and `[llm.profiles.*]` whose line is preceded by a `# magpie` comment.
///
/// The scan is intentionally shallow: it reads the file as text, tracks the current table header
/// and looks at the comment lines immediately above a `key =` line. Anything it cannot attribute
/// is left out rather than guessed.
pub fn magpie_annotated_llm_keys(raw: &str) -> Vec<String> {
    let mut keys = Vec::new();
    let mut section_is_llm = false;
    let mut pending_comment = String::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if let Some(header) = trimmed.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            section_is_llm = header == "llm" || header.starts_with("llm.");
            pending_comment.clear();
            continue;
        }
        if trimmed.starts_with('#') {
            pending_comment.push_str(trimmed);
            pending_comment.push('\n');
            continue;
        }
        if trimmed.is_empty() {
            pending_comment.clear();
            continue;
        }
        let is_annotation = pending_comment.contains("magpie:");
        pending_comment.clear();
        if !section_is_llm || !is_annotation {
            continue;
        }
        if let Some((key, _)) = trimmed.split_once('=') {
            let key = key.trim().trim_matches('"');
            if !key.is_empty() {
                keys.push(key.to_string());
            }
        }
    }
    keys.sort();
    keys.dedup();
    keys
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn env_with(home: &Path) -> EnvOverrides {
        EnvOverrides {
            workbee_managed_dir: Some(home.join("managed")),
            home_dir: Some(home.to_path_buf()),
            ..EnvOverrides::default()
        }
    }

    #[test]
    fn the_managed_directory_follows_the_documented_precedence() {
        let home = Path::new("/home/bee");
        let defaults = EnvOverrides {
            home_dir: Some(home.to_path_buf()),
            ..EnvOverrides::default()
        };
        assert_eq!(
            resolve_managed_dir(&defaults),
            Some(PathBuf::from("/home/bee/.config/workbee/managed"))
        );

        let with_config = EnvOverrides {
            workbee_config: Some(PathBuf::from("/srv/workbee/config.toml")),
            ..defaults.clone()
        };
        assert_eq!(
            resolve_managed_dir(&with_config),
            Some(PathBuf::from("/srv/workbee/managed"))
        );

        let with_env = EnvOverrides {
            workbee_managed_dir: Some(PathBuf::from("~/custom/managed")),
            ..with_config
        };
        assert_eq!(
            resolve_managed_dir(&with_env),
            Some(PathBuf::from("/home/bee/custom/managed"))
        );

        assert_eq!(resolve_managed_dir(&EnvOverrides::default()), None);
    }

    #[test]
    fn a_missing_managed_directory_is_not_an_error() {
        let tmp = tempdir().expect("tmp");
        let missing = tmp.path().join("absent");
        assert_eq!(
            load_managed_instructions(Some(&missing), 1_500).expect("missing is fine"),
            None
        );
        assert!(managed_skill_names(Some(&missing)).is_empty());
        assert_eq!(managed_skill_dir(Some(&missing)), None);
        let report = inspect_managed_dir(&env_with(tmp.path()), 1_500).expect("report");
        assert!(!report.exists);
        assert!(report.describe().contains("does not exist"), "{report:?}");
    }

    #[test]
    fn managed_instructions_keep_their_text_and_drop_only_magpies_markers() {
        let tmp = tempdir().expect("tmp");
        let managed = tmp.path().join("managed");
        std::fs::create_dir_all(&managed).expect("mkdir");
        std::fs::write(
            managed.join(MANAGED_AGENTS_FILE),
            "<!-- magpie:begin · written by magpie from its Library -->\n\
             Always answer in the user's language.\n\
             <!-- magpie:end -->\n",
        )
        .expect("write");
        let loaded = load_managed_instructions(Some(&managed), 1_500)
            .expect("load")
            .expect("instructions");
        assert_eq!(loaded.content, "Always answer in the user's language.");
        assert!(!loaded.truncated);
        assert!(!loaded.content.contains("magpie:begin"), "{loaded:?}");
        assert!(!loaded.content.contains("magpie:end"), "{loaded:?}");
    }

    #[test]
    fn oversized_managed_instructions_are_truncated_with_a_warning() {
        let tmp = tempdir().expect("tmp");
        let managed = tmp.path().join("managed");
        std::fs::create_dir_all(&managed).expect("mkdir");
        std::fs::write(managed.join(MANAGED_AGENTS_FILE), "rule ".repeat(5_000)).expect("write");
        let loaded = load_managed_instructions(Some(&managed), 1_500)
            .expect("load")
            .expect("instructions");
        assert!(loaded.truncated);
        assert!(loaded.estimated_tokens <= 1_500);
        assert!(loaded.bytes > loaded.content.len() as u64);
        let warning = loaded.truncation_warning(1_500).expect("warning");
        assert!(warning.contains("truncated"), "{warning}");
    }

    #[test]
    fn a_file_holding_only_markers_counts_as_no_instructions() {
        let tmp = tempdir().expect("tmp");
        let managed = tmp.path().join("managed");
        std::fs::create_dir_all(&managed).expect("mkdir");
        std::fs::write(
            managed.join(MANAGED_AGENTS_FILE),
            "<!-- magpie:begin · x -->\n\n<!-- magpie:end -->\n",
        )
        .expect("write");
        assert_eq!(
            load_managed_instructions(Some(&managed), 1_500).expect("load"),
            None
        );
        let report = inspect_managed_dir(&env_with(tmp.path()), 1_500).expect("report");
        assert_eq!(report.instructions, None);
        assert!(report.agents_md_bytes.is_some_and(|bytes| bytes > 0));
        assert!(report.describe().contains("empty"), "{report:?}");
    }

    #[test]
    fn managed_skill_names_follow_symbolic_links_and_skip_dangling_ones() {
        let tmp = tempdir().expect("tmp");
        let managed = tmp.path().join("managed");
        let skills = managed.join(MANAGED_SKILLS_DIR);
        let library = tmp.path().join("library");
        std::fs::create_dir_all(library.join("academy-guide")).expect("library skill");
        std::fs::write(library.join("academy-guide/SKILL.md"), "guide").expect("write");
        std::fs::create_dir_all(&skills).expect("skills");
        #[cfg(unix)]
        {
            // Magpie links each skill directory into its own library, which is the shape the
            // listing has to follow.
            std::os::unix::fs::symlink(library.join("academy-guide"), skills.join("academy-guide"))
                .expect("symlink");
            std::os::unix::fs::symlink(tmp.path().join("gone"), skills.join("dangling"))
                .expect("symlink");
        }
        assert_eq!(managed_skill_names(Some(&managed)), vec!["academy-guide"]);
        assert_eq!(
            managed_skill_dir(Some(&managed)),
            Some(skills),
            "the existing directory is what gets prepended"
        );
    }

    #[test]
    fn magpie_comments_mark_the_llm_fields_it_wrote() {
        let raw = "\
[llm]
protocol = \"openai_chat\"
model = \"group/workbee\"
# magpie: points at magpie's local gateway; Disconnect in magpie or `magpie uninstall` undoes it
base_url = \"http://127.0.0.1:3425/v1\"
api_key = \"gw-key\"

[limits]
# magpie: not an llm field
max_steps = 10
";
        assert_eq!(magpie_annotated_llm_keys(raw), vec!["base_url"]);
        let llm = LlmConfig {
            base_url: Some("http://127.0.0.1:3425/v1".to_string()),
            ..LlmConfig::default()
        };
        let tmp = tempdir().expect("tmp");
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, raw).expect("write");
        let origin = llm_origin(Some(&path), &llm, None);
        assert!(origin.any());
        assert_eq!(origin.annotated_keys, vec!["base_url"]);
        assert!(origin.local_gateway);
        assert!(origin.describe().contains("base_url"), "{origin:?}");
    }

    #[test]
    fn a_configuration_nothing_points_at_magpie_reports_no_origin() {
        let llm = LlmConfig {
            base_url: Some("https://api.example.test/v1".to_string()),
            ..LlmConfig::default()
        };
        let origin = llm_origin(None, &llm, None);
        assert!(!origin.any());
        assert!(origin.describe().is_empty());
    }

    #[test]
    fn only_the_default_loopback_port_or_a_named_override_counts_as_the_local_gateway() {
        assert!(is_local_magpie_gateway("http://127.0.0.1:3425/v1", None));
        assert!(is_local_magpie_gateway("http://localhost:3425", None));
        assert!(is_local_magpie_gateway("http://[::1]:3425/v1/", None));
        assert!(!is_local_magpie_gateway("http://127.0.0.1:4000/v1", None));
        assert!(!is_local_magpie_gateway(
            "https://api.example.test:3425",
            None
        ));
        assert!(!is_local_magpie_gateway("http://user@10.0.0.5:3425", None));
        assert!(!is_local_magpie_gateway("not a url", None));

        // A validated WORKBEE_MAGPIE_URL override names the gateway whatever its port.
        let dead = "http://127.0.0.1:59999/v1";
        assert!(!is_local_magpie_gateway(dead, None));
        assert!(is_local_magpie_gateway(dead, Some(dead)));
        assert!(is_local_magpie_gateway(
            "http://127.0.0.1:59999/v1/",
            Some(dead)
        ));
        assert!(!is_local_magpie_gateway(
            dead,
            Some("http://127.0.0.1:3425/v1")
        ));
    }
}
