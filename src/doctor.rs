//! `kit doctor` and `kit fix <id>`: what stands between this machine and editing in Figma, and the repairs kit can do itself.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::bridge::setup::install;
use crate::config::{Credentials, auth_file, bridge_key_file, environment, home, load_config};
use crate::figma::store::private_dir;

const KIT_BRIDGE_ID: &str = "kit-bridge";
const KIT_BRIDGE_NAME: &str = "kit bridge";
/// figma-console-mcp's bridge, which the kit bridge replaces.
const OLD_BRIDGES: [&str; 1] = ["figma-desktop-bridge-mcp"];
/// figma-linux keeps its development plugins in `~/.config/<folder>/settings.json`; the official app has no file to edit.
const FIGMA_LINUX_FOLDERS: [&str; 2] = ["figma-linux-next", "figma-linux"];

const FIGMA_SIGN_IN: &str = "ask the AI \"Sign me in to Figma\" once";
const KIT_RELAUNCH: &str = "close and relaunch kit bridge in Figma (Plugins → Development → kit bridge) so it loads the new files";
const QUIT_FIGMA: &str = "Quit Figma, then run kit fix figma-linux";

const IDS: [&str; 4] = ["bridge-files", "bridge-key", "sign-in", "figma-linux"];

/// Where the setup lives, and what the checks ask the system.
pub struct Setup {
    kit_dir: PathBuf,
    settings_files: Vec<PathBuf>,
    /// Copies of the settings files `kit fix figma-linux` changes go under here, one folder per run.
    backups: PathBuf,
    /// kit was given a personal access token only, so there is no browser sign-in to check.
    token_only: bool,
    figma_running: fn() -> bool,
}

impl Setup {
    fn at(home: &Path, token_only: bool, figma_running: fn() -> bool) -> Setup {
        Setup {
            kit_dir: home.join(".kit"),
            settings_files: FIGMA_LINUX_FOLDERS
                .iter()
                .map(|folder| home.join(".config").join(folder).join("settings.json"))
                .collect(),
            backups: home.join(".kit").join("backups"),
            token_only,
            figma_running,
        }
    }

    fn real() -> Setup {
        let home = home();
        let token_only = matches!(
            load_config(&environment(), &home.join(".kit")),
            Ok(config) if matches!(config.credentials, Credentials::Token(_))
        );
        Setup::at(&home, token_only, figma_linux_running)
    }

    fn plugin_dir(&self) -> PathBuf {
        self.kit_dir.join("plugin")
    }

    fn manifest(&self) -> PathBuf {
        self.plugin_dir().join("manifest.json")
    }

    /// Whether the plugin copy carries the key kit checks; kit refuses a copy without it or with another one.
    fn plugin_keyed(&self) -> bool {
        let read = |file: PathBuf| fs::read_to_string(file).unwrap_or_default();
        let key = read(bridge_key_file(&self.kit_dir));
        let key = key.trim();
        !key.is_empty()
            && read(self.plugin_dir().join("ui.html")).contains(&format!("const KEY = '{key}'"))
    }

    fn existing_settings(&self) -> impl Iterator<Item = &PathBuf> {
        self.settings_files.iter().filter(|file| file.exists())
    }

    /// The existing figma-linux settings files whose plugin list needs a change.
    fn unregistered(&self) -> Vec<&PathBuf> {
        let dir = self.plugin_dir();
        let dir = dir.to_string_lossy();
        self.existing_settings()
            .filter(|file| {
                let settings = fs::read_to_string(file)
                    .ok()
                    .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                    .unwrap_or_default();
                needs_kit_bridge(saved_extensions(&settings), &dir)
            })
            .collect()
    }

    fn import_hint(&self) -> String {
        format!(
            "to edit designs, import the kit bridge once in the Figma desktop app: Plugins → Development → Import plugin from manifest…, then pick {}",
            self.manifest().display()
        )
    }
}

enum Fix {
    /// `kit fix <id>` repairs it; the text says what that does.
    Run(String),
    Manual(String),
}

struct Problem {
    id: &'static str,
    problem: String,
    fix: Fix,
}

enum Finding {
    Ok(String),
    Problem(Problem),
    /// Advice for something kit cannot detect; only in the readable output.
    Hint(String),
}

fn plugin_id(extension: &Value) -> Option<&str> {
    extension.get("lastKnownPluginId")?.as_str()
}

fn is_old_bridge(extension: &Value) -> bool {
    plugin_id(extension).is_some_and(|id| OLD_BRIDGES.contains(&id))
}

fn saved_extensions(settings: &Value) -> &[Value] {
    settings
        .get("app")
        .and_then(|app| app.get("savedExtensions"))
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// Whether figma-linux's list needs a change: kit bridge missing, listed twice or elsewhere, or an old bridge present.
fn needs_kit_bridge(extensions: &[Value], dir: &str) -> bool {
    let mut kit = extensions
        .iter()
        .filter(|e| plugin_id(e) == Some(KIT_BRIDGE_ID));
    let registered = matches!(
        (kit.next(), kit.next()),
        (Some(only), None) if only.get("path").and_then(Value::as_str) == Some(dir)
    );
    !registered || extensions.iter().any(is_old_bridge)
}

/// figma-linux's development plugins with the kit bridge at `dir` and no old bridge; others are kept.
fn with_kit_bridge(extensions: &[Value], dir: &str) -> Vec<Value> {
    let mut list: Vec<Value> = extensions
        .iter()
        .filter(|e| plugin_id(e) != Some(KIT_BRIDGE_ID) && !is_old_bridge(e))
        .cloned()
        .collect();
    let id = list
        .iter()
        .filter_map(|e| e.get("id")?.as_u64())
        .max()
        .unwrap_or(0)
        + 1;
    list.push(json!({
        "id": id,
        "path": dir,
        "lastKnownName": KIT_BRIDGE_NAME,
        "lastKnownPluginId": KIT_BRIDGE_ID,
        "cachedContainsWidget": false,
        "files": ["manifest.json", "code.js", "ui.html"],
    }));
    list
}

fn check(setup: &Setup) -> Vec<Finding> {
    let mut findings = Vec::new();
    let plugin_dir = setup.plugin_dir();
    if !setup.manifest().exists() {
        findings.push(Finding::Problem(Problem {
            id: "bridge-files",
            problem: "the kit bridge plugin files are missing".into(),
            fix: Fix::Run(format!("writes them to {}", plugin_dir.display())),
        }));
    } else if !setup.plugin_keyed() {
        findings.push(Finding::Problem(Problem {
            id: "bridge-key",
            problem: "the kit bridge plugin files lack kit's key, so kit refuses them".into(),
            fix: Fix::Run(format!(
                "rewrites the files with the key; then {KIT_RELAUNCH}"
            )),
        }));
    } else {
        findings.push(Finding::Ok(format!(
            "the kit bridge plugin files are in {} with kit's key",
            plugin_dir.display()
        )));
    }

    if setup.token_only {
        findings.push(Finding::Ok(
            "FIGMA_TOKEN is set, so there is no sign-in to do".into(),
        ));
    } else if auth_file(&setup.kit_dir).exists() {
        findings.push(Finding::Ok("signed in to Figma".into()));
    } else {
        findings.push(Finding::Problem(Problem {
            id: "sign-in",
            problem: "not signed in to Figma yet".into(),
            fix: Fix::Manual(FIGMA_SIGN_IN.into()),
        }));
    }

    let unregistered = setup.unregistered();
    let running = !unregistered.is_empty() && (setup.figma_running)();
    let mut any_settings = false;
    for file in setup.existing_settings() {
        any_settings = true;
        if !unregistered.contains(&file) {
            findings.push(Finding::Ok(format!(
                "the kit bridge is registered in {}",
                file.display()
            )));
            continue;
        }
        findings.push(Finding::Problem(Problem {
            id: "figma-linux",
            problem: format!(
                "the kit bridge is not registered in {}, or an old bridge is",
                file.display()
            ),
            fix: if running {
                Fix::Manual(QUIT_FIGMA.into())
            } else {
                Fix::Run(
                    "registers the kit bridge there, replacing any old bridge, after saving a copy of the file"
                        .into(),
                )
            },
        }));
    }
    if !any_settings {
        findings.push(Finding::Hint(setup.import_hint()));
    }
    findings
}

fn problems(findings: &[Finding]) -> impl Iterator<Item = &Problem> {
    findings.iter().filter_map(|finding| match finding {
        Finding::Problem(problem) => Some(problem),
        _ => None,
    })
}

fn report_json(findings: &[Finding]) -> Value {
    let list: Vec<Value> = problems(findings)
        .map(|p| {
            json!({
                "id": p.id,
                "problem": p.problem,
                "optional": false,
                "pending": false,
                "fix": match &p.fix {
                    Fix::Run(say) => json!({ "run": ["kit", "fix", p.id], "say": say }),
                    Fix::Manual(manual) => json!({ "manual": manual }),
                },
            })
        })
        .collect();
    json!({ "problems": list })
}

fn report_lines(findings: &[Finding]) -> Vec<String> {
    findings
        .iter()
        .map(|finding| match finding {
            Finding::Ok(text) => format!("✔ {text}"),
            Finding::Problem(p) => match &p.fix {
                Fix::Run(say) => format!("✘ {}: run kit fix {} ({say})", p.problem, p.id),
                Fix::Manual(manual) => format!("✘ {}: {manual}", p.problem),
            },
            Finding::Hint(text) => format!("  hint: {text}"),
        })
        .collect()
}

/// `2026-12-04T13-14-15-123Z`: the UTC time as a folder name.
fn backup_stamp(now: SystemTime) -> String {
    let since = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    let (days, seconds) = (since.as_secs() / 86_400, since.as_secs() % 86_400);
    // Days to a calendar date (Howard Hinnant's civil_from_days), for dates from 1970 on.
    let shifted = days + 719_468;
    let (era, day_of_era) = (shifted / 146_097, shifted % 146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}-{:02}-{:02}-{:03}Z",
        seconds / 3_600,
        seconds % 3_600 / 60,
        seconds % 60,
        since.subsec_millis()
    )
}

/// Registers the kit bridge in `file`, after copying the file as it was into `backup_dir`.
fn register(file: &Path, backup_dir: &Path, plugin_dir: &str) -> Result<PathBuf, String> {
    let name = |path: &Path| path.file_name().map(PathBuf::from).unwrap_or_default();
    let text =
        fs::read_to_string(file).map_err(|e| format!("cannot read {}: {e}", file.display()))?;
    let mut settings: Value = serde_json::from_str(&text)
        .map_err(|e| format!("{} is not valid JSON: {e}", file.display()))?;
    let list = Value::Array(with_kit_bridge(saved_extensions(&settings), plugin_dir));
    let Value::Object(root) = &mut settings else {
        return Err(format!("{} is not a JSON object", file.display()));
    };
    match root.entry("app").or_insert(Value::Null) {
        Value::Object(app) => {
            app.insert("savedExtensions".into(), list);
        }
        other => *other = json!({ "savedExtensions": list }),
    }
    let body = serde_json::to_string_pretty(&settings).map_err(|e| e.to_string())?;

    // Both figma-linux builds name the file settings.json: keep each copy under its own folder name.
    let folder = backup_dir.join(name(file.parent().unwrap_or(file)));
    let copy = folder.join(name(file));
    private_dir(&folder)
        .and_then(|()| fs::copy(file, &copy))
        .map_err(|e| format!("cannot copy {} to {}: {e}", file.display(), copy.display()))?;
    fs::write(file, body + "\n").map_err(|e| format!("cannot write {}: {e}", file.display()))?;
    Ok(copy)
}

fn fix_figma_linux(setup: &Setup, now: SystemTime) -> Result<String, String> {
    let unregistered = setup.unregistered();
    if unregistered.is_empty() {
        return Ok(if setup.existing_settings().next().is_some() {
            "The kit bridge is already registered in figma-linux; nothing changed.".into()
        } else {
            format!(
                "figma-linux has no settings file here, so there is nothing to register; {}.",
                setup.import_hint()
            )
        });
    }
    if (setup.figma_running)() {
        return Err(format!(
            "Figma is open, so the kit bridge was not registered. {QUIT_FIGMA}."
        ));
    }
    let plugin_dir = setup.plugin_dir();
    let plugin_dir = plugin_dir.to_string_lossy();
    let backup_dir = setup.backups.join(backup_stamp(now)).join("figma");
    let mut said = Vec::new();
    for file in unregistered {
        let copy = register(file, &backup_dir, &plugin_dir).map_err(|why| {
            let done = said.join("\n");
            format!(
                "{done}{}{why}. By hand: quit Figma, then in {} set app.savedExtensions to one entry for the kit bridge, or {}.",
                if done.is_empty() { "" } else { "\n" },
                file.display(),
                setup.import_hint()
            )
        })?;
        said.push(format!(
            "Registered the kit bridge in {}, replacing any old bridge (the file as it was: {}).",
            file.display(),
            copy.display()
        ));
    }
    said.push(
        "Open a design in Figma, then Plugins → Development → kit bridge, to let the AI edit it."
            .into(),
    );
    Ok(said.join("\n"))
}

/// Repairs the problem `id`; answers with what it did, or with why not and how to do it by hand.
fn fix(setup: &Setup, id: &str, now: SystemTime) -> Result<String, String> {
    match id {
        "bridge-files" | "bridge-key" => {
            let dir = install(&setup.kit_dir).map_err(|e| {
                format!(
                    "cannot write the kit bridge plugin files: {e}. By hand: make sure you can write to {}, then run kit plugin.",
                    setup.kit_dir.display()
                )
            })?;
            let wrote = format!("Wrote the kit bridge plugin files to {}.", dir.display());
            Ok(if id == "bridge-key" {
                format!("{wrote} Now {KIT_RELAUNCH}.")
            } else {
                wrote
            })
        }
        "sign-in" => Err(format!(
            "kit cannot sign you in from the command line: {FIGMA_SIGN_IN}."
        )),
        "figma-linux" => fix_figma_linux(setup, now),
        _ => Err(format!(
            "unknown problem \"{id}\". Known: {}.",
            IDS.join(", ")
        )),
    }
}

/// Whether figma-linux runs, which rewrites its settings file when it quits.
#[cfg(target_os = "linux")]
fn figma_linux_running() -> bool {
    const NAME: &[u8] = b"figma-linux";
    // `kit fix figma-linux` and the shells that started it carry the name too.
    let parent = |pid: u32| -> Option<u32> {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        stat.rsplit_once(')')?
            .1
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()
    };
    let mut own = vec![std::process::id()];
    while let Some(pid) = own
        .last()
        .and_then(|&pid| parent(pid))
        .filter(|&pid| pid > 0)
    {
        own.push(pid);
    }
    fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| {
            let pid = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok());
            pid.is_some_and(|pid| !own.contains(&pid))
                && fs::read(entry.path().join("cmdline"))
                    .is_ok_and(|line| line.windows(NAME.len()).any(|part| part == NAME))
        })
}

#[cfg(not(target_os = "linux"))]
fn figma_linux_running() -> bool {
    false
}

/// `kit doctor [--json]`; answers with the exit code.
pub fn doctor_command(flag: Option<&str>) -> i32 {
    let json = match flag {
        None => false,
        Some("--json") => true,
        Some(other) => {
            eprintln!("kit: unknown option \"{other}\". Usage: kit doctor [--json]");
            return 2;
        }
    };
    let findings = check(&Setup::real());
    if json {
        println!("{}", report_json(&findings));
        return 0;
    }
    for line in report_lines(&findings) {
        println!("{line}");
    }
    i32::from(problems(&findings).next().is_some())
}

/// `kit fix <id>`; answers with the exit code.
pub fn fix_command(id: Option<&str>) -> i32 {
    let Some(id) = id else {
        eprintln!("kit: usage: kit fix <id>. Known: {}.", IDS.join(", "));
        return 2;
    };
    match fix(&Setup::real(), id, SystemTime::now()) {
        Ok(said) => {
            println!("{said}");
            0
        }
        Err(why) => {
            eprintln!("kit: {why}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;

    /// A fresh home folder under the system temp folder, removed on drop.
    struct Home(PathBuf);

    impl Home {
        fn new() -> Home {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("kit-doctor-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Home(dir)
        }

        fn setup(&self) -> Setup {
            Setup::at(&self.0, false, || false)
        }

        fn write(&self, path: &str, content: &str) -> PathBuf {
            // By component, so the path reads as kit's own does on Windows too.
            let file = self.0.join(path.split('/').collect::<PathBuf>());
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, content).unwrap();
            file
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn ids(setup: &Setup) -> Vec<&'static str> {
        problems(&check(setup)).map(|p| p.id).collect()
    }

    fn stamp() -> SystemTime {
        UNIX_EPOCH + Duration::from_millis(1_700_000_000_123)
    }

    #[test]
    fn the_list_needs_a_change_unless_the_kit_bridge_is_there_once_at_its_folder_with_no_old_bridge()
     {
        let kit = |path: &str| json!({ "id": 1, "path": path, "lastKnownPluginId": "kit-bridge" });
        let other = json!({ "id": 7, "path": "/x", "lastKnownPluginId": "other" });
        let old = json!({ "id": 2, "lastKnownPluginId": "figma-desktop-bridge-mcp" });
        assert!(needs_kit_bridge(&[], "/p"));
        assert!(needs_kit_bridge(std::slice::from_ref(&other), "/p"));
        assert!(!needs_kit_bridge(&[other, kit("/p")], "/p"));
        assert!(needs_kit_bridge(&[kit("/elsewhere")], "/p"));
        assert!(needs_kit_bridge(&[kit("/p"), kit("/p")], "/p"));
        assert!(needs_kit_bridge(&[kit("/p"), old], "/p"));
    }

    #[test]
    fn registering_keeps_other_plugins_drops_old_bridges_and_takes_the_next_id() {
        let list = [
            json!({ "id": 4, "path": "/x", "lastKnownPluginId": "other", "extra": true }),
            json!({ "id": 9, "lastKnownPluginId": "figma-desktop-bridge-mcp" }),
            json!({ "id": 2, "path": "/elsewhere", "lastKnownPluginId": "kit-bridge" }),
            json!({ "path": "/no-id" }),
        ];
        let result = with_kit_bridge(&list, "/p");
        assert_eq!(
            result,
            [
                list[0].clone(),
                list[3].clone(),
                json!({
                    "id": 5,
                    "path": "/p",
                    "lastKnownName": "kit bridge",
                    "lastKnownPluginId": "kit-bridge",
                    "cachedContainsWidget": false,
                    "files": ["manifest.json", "code.js", "ui.html"],
                }),
            ]
        );
        assert!(!needs_kit_bridge(&result, "/p"));
        assert_eq!(with_kit_bridge(&[], "/p")[0]["id"], 1);
    }

    #[test]
    fn an_empty_home_lacks_the_plugin_files_and_the_sign_in_and_gets_the_import_hint() {
        let home = Home::new();
        let findings = check(&home.setup());
        assert_eq!(ids(&home.setup()), ["bridge-files", "sign-in"]);
        let report = report_json(&findings);
        assert_eq!(
            report["problems"][0]["fix"]["run"],
            json!(["kit", "fix", "bridge-files"])
        );
        assert_eq!(
            report["problems"][1]["fix"],
            json!({ "manual": FIGMA_SIGN_IN })
        );
        // The import cannot be detected, so it is a hint for the reader and not a problem.
        let lines = report_lines(&findings);
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("  hint: ") && l.contains("Import plugin from manifest"))
        );
        assert!(!report.to_string().contains("Import plugin"));
    }

    #[test]
    fn plugin_files_without_kits_key_or_with_another_key_are_a_problem() {
        let home = Home::new();
        home.write(".kit/auth.json", "{}");
        home.write(".kit/plugin/manifest.json", "{}");
        home.write(".kit/plugin/ui.html", "const KEY = 'KIT_BRIDGE_KEY'");
        assert_eq!(ids(&home.setup()), ["bridge-key"]);
        home.write(".kit/bridge.key", "k3y\n");
        assert_eq!(ids(&home.setup()), ["bridge-key"]);
        let report = report_json(&check(&home.setup()));
        let say = report["problems"][0]["fix"]["say"].as_str().unwrap();
        assert!(say.contains(KIT_RELAUNCH), "{say}");
        home.write(".kit/plugin/ui.html", "const KEY = 'k3y'");
        assert_eq!(ids(&home.setup()), [] as [&str; 0]);
        assert_eq!(
            report_json(&check(&home.setup())),
            json!({ "problems": [] })
        );
    }

    #[test]
    fn fixing_the_key_rewrites_the_plugin_files_and_says_to_relaunch_the_plugin() {
        let home = Home::new();
        home.write(".kit/plugin/manifest.json", "{}");
        home.write(".kit/plugin/ui.html", "const KEY = 'KIT_BRIDGE_KEY'");
        let said = fix(&home.setup(), "bridge-key", stamp()).unwrap();
        assert!(said.contains(KIT_RELAUNCH), "{said}");
        assert_eq!(ids(&home.setup()), ["sign-in"]);
    }

    #[test]
    fn a_personal_access_token_needs_no_sign_in() {
        let home = Home::new();
        let setup = Setup::at(&home.0, true, || false);
        assert_eq!(ids(&setup), ["bridge-files"]);
    }

    #[test]
    fn each_figma_linux_settings_file_without_the_kit_bridge_or_with_an_old_one_is_a_problem() {
        let home = Home::new();
        let plugin = home.0.join(".kit").join("plugin");
        let registered = json!({ "app": { "savedExtensions": [
            { "id": 1, "path": plugin.to_str().unwrap(), "lastKnownPluginId": "kit-bridge" },
        ] } });
        home.write(".config/figma-linux/settings.json", &registered.to_string());
        let figma = |setup: &Setup| ids(setup).iter().filter(|id| **id == "figma-linux").count();
        assert_eq!(figma(&home.setup()), 0);

        let next = home.write(".config/figma-linux-next/settings.json", "{}");
        let mut with_old = registered.clone();
        with_old["app"]["savedExtensions"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "id": 2, "lastKnownPluginId": "figma-desktop-bridge-mcp" }));
        home.write(".config/figma-linux/settings.json", &with_old.to_string());
        assert_eq!(figma(&home.setup()), 2);
        let findings = check(&home.setup());
        let first = problems(&findings).find(|p| p.id == "figma-linux").unwrap();
        assert!(
            first.problem.contains(next.to_str().unwrap()),
            "{}",
            first.problem
        );
        assert!(matches!(first.fix, Fix::Run(_)));
        assert!(!report_lines(&findings).iter().any(|l| l.contains("hint")));

        // While Figma runs it would overwrite the file, so the fix is to quit it first.
        let open = check(&Setup::at(&home.0, false, || true));
        let report = report_json(&open);
        let fixes: Vec<&Value> = report["problems"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|p| p["id"] == "figma-linux")
            .map(|p| &p["fix"])
            .collect();
        assert_eq!(fixes, [&json!({ "manual": QUIT_FIGMA }); 2]);
    }

    #[test]
    fn fix_figma_linux_registers_the_bridge_keeps_every_other_key_in_order_and_backs_the_file_up() {
        let home = Home::new();
        let before = r#"{"zoom":1.5,"app":{"theme":"dark","savedExtensions":[{"id":3,"path":"/x","lastKnownPluginId":"other"},{"id":8,"lastKnownPluginId":"figma-desktop-bridge-mcp"}],"last":true},"ui":{"scale":2}}"#;
        let file = home.write(".config/figma-linux-next/settings.json", before);
        let bare = home.write(".config/figma-linux/settings.json", r#"{"ui":1}"#);
        let setup = home.setup();
        let plugin = setup.plugin_dir();

        let said = fix(&setup, "figma-linux", stamp()).unwrap();

        let entry = |id: u64| {
            json!({
                "id": id,
                "path": plugin.to_str().unwrap(),
                "lastKnownName": "kit bridge",
                "lastKnownPluginId": "kit-bridge",
                "cachedContainsWidget": false,
                "files": ["manifest.json", "code.js", "ui.html"],
            })
        };
        let expected = json!({
            "zoom": 1.5,
            "app": {
                "theme": "dark",
                "savedExtensions": [{ "id": 3, "path": "/x", "lastKnownPluginId": "other" }, entry(4)],
                "last": true,
            },
            "ui": { "scale": 2 },
        });
        // Text, not values: the key order must survive too.
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            serde_json::to_string_pretty(&expected).unwrap() + "\n"
        );
        assert_eq!(
            fs::read_to_string(&bare).unwrap(),
            serde_json::to_string_pretty(
                &json!({ "ui": 1, "app": { "savedExtensions": [entry(1)] } })
            )
            .unwrap()
                + "\n"
        );

        let backups = ["backups", "2023-11-14T22-13-20-123Z", "figma"]
            .iter()
            .fold(home.0.join(".kit"), |dir, part| dir.join(part));
        let copy = backups.join("figma-linux-next").join("settings.json");
        assert_eq!(fs::read_to_string(&copy).unwrap(), before);
        assert_eq!(
            fs::read_to_string(backups.join("figma-linux").join("settings.json")).unwrap(),
            r#"{"ui":1}"#
        );
        assert!(said.contains(copy.to_str().unwrap()), "{said}");
        #[cfg(unix)]
        for dir in [
            backups.as_path(),
            copy.parent().unwrap(),
            &home.0.join(".kit/backups"),
        ] {
            let mode =
                std::os::unix::fs::PermissionsExt::mode(&fs::metadata(dir).unwrap().permissions());
            assert_eq!(mode & 0o777, 0o700, "{}", dir.display());
        }

        assert!(!ids(&setup).contains(&"figma-linux"));
        // Nothing left to do: no second backup, no change.
        let again = fix(&setup, "figma-linux", stamp() + Duration::from_secs(60)).unwrap();
        assert!(again.contains("already registered"), "{again}");
        assert_eq!(
            fs::read_dir(home.0.join(".kit/backups")).unwrap().count(),
            1
        );
    }

    #[test]
    fn fix_figma_linux_refuses_while_figma_runs_and_changes_nothing() {
        let home = Home::new();
        let file = home.write(".config/figma-linux/settings.json", r#"{"app":{}}"#);
        let setup = Setup::at(&home.0, false, || true);
        let why = fix(&setup, "figma-linux", stamp()).unwrap_err();
        assert!(why.contains(QUIT_FIGMA), "{why}");
        assert_eq!(fs::read_to_string(&file).unwrap(), r#"{"app":{}}"#);
        assert!(!home.0.join(".kit/backups").exists());
    }

    #[test]
    fn a_settings_file_that_is_not_json_is_left_alone_with_the_way_to_do_it_by_hand() {
        let home = Home::new();
        let file = home.write(".config/figma-linux/settings.json", "{ broken");
        assert!(ids(&home.setup()).contains(&"figma-linux"));
        let why = fix(&home.setup(), "figma-linux", stamp()).unwrap_err();
        assert!(
            why.contains("is not valid JSON") && why.contains("By hand"),
            "{why}"
        );
        assert_eq!(fs::read_to_string(&file).unwrap(), "{ broken");
        assert!(!home.0.join(".kit/backups").exists());
    }

    #[test]
    fn an_unknown_id_lists_the_known_ones_and_sign_in_says_how_to_do_it_by_hand() {
        let home = Home::new();
        let why = fix(&home.setup(), "nope", stamp()).unwrap_err();
        assert!(
            why.contains("bridge-files, bridge-key, sign-in, figma-linux"),
            "{why}"
        );
        let why = fix(&home.setup(), "sign-in", stamp()).unwrap_err();
        assert!(why.contains(FIGMA_SIGN_IN), "{why}");
    }
}
