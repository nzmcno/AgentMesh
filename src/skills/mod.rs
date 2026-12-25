//! Skills: reusable instructions in the open `SKILL.md` format. They are text
//! for a prompt and never a permission.
//!
//! Built-in ones are part of the program. The owner can add some for himself,
//! and a project can bring its own, which count only after the owner has
//! approved exactly that version. Scripts next to a skill are never run.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::domain::{Role, Stage, hash};

const BUILT_IN: [&str; 10] = [
    include_str!("../../skills/plan/SKILL.md"),
    include_str!("../../skills/plan-review/SKILL.md"),
    include_str!("../../skills/implement/SKILL.md"),
    include_str!("../../skills/code-review/SKILL.md"),
    include_str!("../../skills/test/SKILL.md"),
    include_str!("../../skills/fix/SKILL.md"),
    include_str!("../../skills/pr-prepare/SKILL.md"),
    include_str!("../../skills/merge-check/SKILL.md"),
    include_str!("../../skills/research/SKILL.md"),
    include_str!("../../skills/quality-audit/SKILL.md"),
];

/// A skill goes into a prompt, so it has to be short.
const MAX_FILE: u64 = 32 * 1024;
/// Folders of a project that may hold skills.
const PROJECT_DIRS: [&str; 2] = [".agents/skills", ".clawmesh/skills"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    BuiltIn,
    User,
    Project,
}

impl Source {
    pub fn label(self) -> &'static str {
        match self {
            Source::BuiltIn => "built in",
            Source::User => "yours",
            Source::Project => "from the project",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub source: Source,
    /// Without the header.
    pub body: String,
    /// Of the complete file.
    pub hash: String,
    /// `None` for a built-in one.
    pub path: Option<PathBuf>,
}

/// What was found, and what was not usable and why.
#[derive(Debug, Default)]
pub struct Found {
    pub skills: Vec<Skill>,
    pub problems: Vec<String>,
}

impl Found {
    /// The one that counts for each name: an approved one of the project, then
    /// the owner's, then the built-in one.
    pub fn choose(&self, is_trusted: impl Fn(&Skill) -> bool) -> BTreeMap<&str, &Skill> {
        let mut chosen: BTreeMap<&str, &Skill> = BTreeMap::new();
        for skill in self.skills.iter().filter(|s| s.source != Source::Project || is_trusted(s)) {
            let slot = chosen.entry(&skill.name).or_insert(skill);
            if skill.source > slot.source {
                *slot = skill;
            }
        }
        chosen
    }
}

/// The skills of every project, read together.
#[derive(Debug, Default)]
pub struct Shelf {
    /// By project; the empty name stands for none.
    found: BTreeMap<String, Found>,
}

impl Shelf {
    pub const fn empty() -> Self {
        Self { found: BTreeMap::new() }
    }

    /// Reads files, so not inside a transaction.
    pub fn read(cfg: &Config) -> Self {
        let user = user_dir();
        let mut found = BTreeMap::from([(String::new(), discover(user.as_deref(), None))]);
        for (name, project) in &cfg.projects {
            found.insert(name.clone(), discover(user.as_deref(), Some(&project.path)));
        }
        Self { found }
    }

    pub fn of(&self, project: Option<&str>) -> &Found {
        static NOTHING: Found = Found { skills: vec![], problems: vec![] };
        self.found.get(project.unwrap_or_default()).unwrap_or(&NOTHING)
    }
}

/// Look in all places.
pub fn discover(user_dir: Option<&Path>, project: Option<&Path>) -> Found {
    let mut found = Found::default();
    for text in BUILT_IN {
        match parse(text) {
            Ok((name, description, body)) => {
                let hash = hash(text);
                found.skills.push(Skill { name, description, source: Source::BuiltIn, body, hash, path: None });
            }
            Err(e) => found.problems.push(format!("a built-in skill: {e}")),
        }
    }
    if let Some(dir) = user_dir {
        scan(dir, dir, Source::User, &mut found);
    }
    for dir in project.iter().flat_map(|p| PROJECT_DIRS.map(|d| (p, p.join(d)))) {
        scan(&dir.1, dir.0, Source::Project, &mut found);
    }
    found
}

/// `~/.config/clawmesh/skills`
pub fn user_dir() -> Option<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).filter(|p| p.is_absolute());
    let config = config.or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    Some(config.join("clawmesh/skills"))
}

/// Every file has to be inside `root` after following symlinks.
fn scan(dir: &Path, root: &Path, source: Source, found: &mut Found) {
    let (Ok(entries), Ok(root)) = (std::fs::read_dir(dir), root.canonicalize()) else { return };
    let mut folders: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    folders.sort();
    for folder in folders.into_iter().take(100) {
        let file = folder.join("SKILL.md");
        if !file.exists() {
            continue;
        }
        match read(&file, &folder, &root) {
            Ok((name, description, body, hash)) => {
                // The second folder of a project does not override the first.
                if found.skills.iter().any(|s| s.source == source && s.name == name) {
                    found.problems.push(format!("{}: there is another skill {name}", file.display()));
                    continue;
                }
                found.skills.push(Skill { name, description, source, body, hash, path: Some(file) });
            }
            Err(e) => found.problems.push(format!("{}: {e}", file.display())),
        }
    }
}

fn read(file: &Path, folder: &Path, root: &Path) -> Result<(String, String, String, String), String> {
    let real = file.canonicalize().map_err(|e| e.to_string())?;
    if !real.starts_with(root) {
        return Err("it points outside of its folder".into());
    }
    let size = real.metadata().map_err(|e| e.to_string())?.len();
    if size > MAX_FILE {
        return Err(format!("larger than {} KB", MAX_FILE / 1024));
    }
    let text = std::fs::read_to_string(&real).map_err(|e| e.to_string())?;
    let (name, description, body) = parse(&text)?;
    if folder.file_name().and_then(|n| n.to_str()) != Some(&name) {
        return Err(format!("its name is {name:?}, which has to be the name of the folder"));
    }
    Ok((name, description, body, hash(&text)))
}

/// Name, description and body. Reads the part of YAML that the format needs:
/// `key: value` with the value on the same line or indented below.
fn parse(text: &str) -> Result<(String, String, String), String> {
    let text = text.replace("\r\n", "\n");
    let rest = text.strip_prefix("---\n").ok_or("there is no header")?;
    let (header, body) = rest.split_once("\n---\n").ok_or("the header has no end")?;
    let mut fields: Vec<(String, String)> = vec![];
    for line in header.lines() {
        if line.starts_with([' ', '\t']) {
            if let Some((_, value)) = fields.last_mut() {
                value.push(' ');
                value.push_str(line.trim());
            }
        } else if let Some((key, value)) = line.split_once(':') {
            let value = value.trim();
            let value = if ["|", ">", "|-", ">-"].contains(&value) { "" } else { value };
            fields.push((key.trim().to_owned(), value.to_owned()));
        }
    }
    let field = |name: &str| {
        let value = fields.iter().find(|(key, _)| key == name).map(|(_, value)| value.trim())?;
        let quoted = ['"', '\''].iter().find_map(|q| value.strip_prefix(*q)?.strip_suffix(*q));
        Some(quoted.unwrap_or(value).to_owned())
    };
    let name = field("name").filter(|n| is_name(n)).ok_or("the name is missing or not allowed")?;
    let description = field("description").filter(|d| !d.is_empty()).ok_or("the description is missing")?;
    if description.chars().count() > 1_024 {
        return Err("the description is longer than 1024 characters".into());
    }
    Ok((name, description, body.trim().to_owned()))
}

/// Lowercase letters, digits and single hyphens between them.
pub fn is_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.split('-').all(|part| !part.is_empty())
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// The skill that goes with a task of the workflow.
pub fn for_task(role: Role, stage: Stage) -> Option<&'static str> {
    match (role, stage) {
        (Role::Lead | Role::Planner, Stage::Plan) => Some("plan"),
        (Role::Lead, Stage::Pr | Stage::Test) => Some("pr-prepare"),
        (Role::Critic | Role::PlanReviewer, _) => Some("plan-review"),
        (Role::Implementer, Stage::Repair) => Some("fix"),
        (Role::Implementer, _) => Some("implement"),
        (Role::CodeReviewer, _) => Some("code-review"),
        (Role::Tester, _) => Some("test"),
        (Role::QualityAuditor, _) => Some("quality-audit"),
        (Role::Lead | Role::Planner | Role::Advisor, _) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, dir: &str, name: &str, text: &str) {
        let folder = root.join(dir).join(name);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("SKILL.md"), text).unwrap();
    }

    fn skill(name: &str, body: &str) -> String {
        format!("---\nname: {name}\ndescription: >\n  Does\n  things.\nlicense: MIT\n---\n{body}\n")
    }

    #[test]
    fn the_built_in_skills_are_valid() {
        let found = discover(None, None);
        assert!(found.problems.is_empty(), "{:?}", found.problems);
        assert_eq!(found.skills.len(), BUILT_IN.len());
        for role in Role::ALL {
            for stage in Stage::ALL {
                let name = for_task(*role, *stage);
                assert!(name.is_none_or(|n| found.skills.iter().any(|s| s.name == n)), "{role} {stage}");
            }
        }
    }

    #[test]
    fn an_approved_project_skill_wins_over_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let (user, project) = (dir.path().join("user"), dir.path().join("project"));
        write(&user, "", "plan", &skill("plan", "mine"));
        write(&project, ".agents/skills", "plan", &skill("plan", "theirs"));
        write(&project, ".clawmesh/skills", "deploy", &skill("deploy", "new"));
        let found = discover(Some(&user), Some(&project));
        assert!(found.problems.is_empty(), "{:?}", found.problems);

        let nothing = found.choose(|_| false);
        assert_eq!((nothing["plan"].body.as_str(), nothing.get("deploy")), ("mine", None));
        assert_eq!(nothing["plan"].description, "Does things.");
        assert_eq!(nothing["fix"].source, Source::BuiltIn);
        let all = found.choose(|_| true);
        assert_eq!((all["plan"].body.as_str(), all["deploy"].body.as_str()), ("theirs", "new"));
    }

    #[test]
    fn files_that_are_not_what_they_say_are_left_out() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        write(&project, ".agents/skills", "other", &skill("plan", "x"));
        write(&project, ".agents/skills", "Bad", &skill("Bad", "x"));
        write(&project, ".agents/skills", "empty", "no header");
        write(&project, ".agents/skills", "huge", &skill("huge", &"x".repeat(40_000)));
        write(dir.path(), "outside", "secret", &skill("secret", "x"));
        let link = project.join(".agents/skills/secret");
        std::os::unix::fs::symlink(dir.path().join("outside/secret"), link).unwrap();
        let found = discover(None, Some(&project));
        assert!(found.skills.iter().all(|s| s.source == Source::BuiltIn));
        assert_eq!(found.problems.len(), 5, "{:?}", found.problems);
        assert!(found.problems.iter().any(|p| p.contains("points outside")));
    }

    #[test]
    fn names_follow_the_specification() {
        for good in ["plan", "a-b-2"] {
            assert!(is_name(good), "{good}");
        }
        for bad in ["", "-a", "a-", "a--b", "A", "a_b", "a/b", "..", &"a".repeat(65)] {
            assert!(!is_name(bad), "{bad}");
        }
    }

    proptest::proptest! {
        #[test]
        fn no_file_is_a_problem(text in "(---\n)?(name: \\PC{0,10}\n| \\PC{0,10}\n|\\PC{0,10}:\n|---\n|\\PC{0,20}){0,8}") {
            let _ = parse(&text);
        }
    }
}
