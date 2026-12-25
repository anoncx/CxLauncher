use super::mods::{bare_name, install_into, Content};
use super::play::{Once, Ready, Run};
use super::{later, App, Core};
use crate::game::Level;
use crate::install::Stage;
use crate::mc::loader::Loader;
use crate::mc::{meta, modmeta, modrinth};
use crate::store::{Profile, AGENT};
use crate::sys::Machine;
use regex::Regex;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

const ANSWER_WAIT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(200);
const REPORT_LIMIT: usize = 20_000;
const NO_POPUPS: &str = "-Djava.awt.headless=true";
const LOADERS: [&str; 5] = ["fabric", "quilt", "forge", "neoforge", "vanilla"];

type Job = Box<dyn FnOnce(&mut App) + Send>;

fn guarded<T: Send + 'static>(f: impl FnOnce(&mut App) -> T + Send + 'static) -> (Job, Receiver<T>, Arc<AtomicBool>) {
    let (tx, rx) = mpsc::channel();
    let claimed = Arc::new(AtomicBool::new(false));
    let claim = claimed.clone();
    let job = Box::new(move |app: &mut App| {
        if !claim.swap(true, Ordering::SeqCst) {
            let _ = tx.send(f(app));
        }
    });
    (job, rx, claimed)
}

fn settle<T>(rx: Receiver<T>, claimed: &AtomicBool, wait: Duration) -> Result<T, String> {
    match rx.recv_timeout(wait) {
        Ok(value) => Ok(value),
        Err(RecvTimeoutError::Timeout) if claimed.swap(true, Ordering::SeqCst) => rx.recv().map_err(|_| "CxLauncher is closing".into()),
        Err(RecvTimeoutError::Timeout) => Err("CxLauncher is busy, close any open file dialog and try again".into()),
        Err(RecvTimeoutError::Disconnected) => Err("CxLauncher is closing".into()),
    }
}

fn ask<T: Send + 'static>(f: impl FnOnce(&mut App) -> T + Send + 'static) -> Result<T, String> {
    let (job, rx, claimed) = guarded(f);
    later(job);
    settle(rx, &claimed, ANSWER_WAIT)
}

fn parse<T: DeserializeOwned>(args: &Value) -> Result<T, String> {
    let args = if args.is_null() { json!({}) } else { args.clone() };
    serde_json::from_value(args).map_err(|e| e.to_string())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Nothing {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Which {
    profile: String,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Edit {
    profile: Option<String>,
    name: Option<String>,
    minecraft: Option<String>,
    loader: Option<String>,
    loader_version: Option<String>,
    memory_mb: Option<u32>,
    jvm_args: Option<String>,
    server: Option<String>,
    cxvisuals: Option<bool>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Versions {
    snapshots: bool,
    query: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Search {
    query: String,
    minecraft: Option<String>,
    loader: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Install {
    profile: String,
    mods: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddFile {
    profile: String,
    path: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Switch {
    profile: String,
    file: String,
    enabled: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Remove {
    profile: String,
    file: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Start {
    profile: String,
    #[serde(default)]
    jvm_args: String,
    #[serde(default)]
    world: String,
    #[serde(default)]
    server: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Wait {
    session: u64,
    until: Option<String>,
    pattern: Option<String>,
    #[serde(default)]
    since: u64,
    timeout_seconds: Option<u64>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ReadLog {
    since: Option<u64>,
    session: Option<u64>,
    limit: Option<usize>,
    level: Option<String>,
    contains: Option<String>,
}

pub fn call(name: &str, args: &Value) -> Result<Value, String> {
    match name {
        "launcher_status" => parse::<Nothing>(args).and_then(|_| ask(status)),
        "list_profiles" => parse::<Nothing>(args).and_then(|_| ask(list_profiles)),
        "get_profile" => describe(parse::<Which>(args)?.profile),
        "create_profile" => create(parse(args)?),
        "update_profile" => update(parse(args)?),
        "delete_profile" => delete(parse::<Which>(args)?.profile),
        "list_minecraft_versions" => versions(parse(args)?),
        "search_mods" => search(parse(args)?),
        "install_mods" => install(parse(args)?),
        "add_mod_file" => add_file(parse(args)?),
        "set_mod_enabled" => switch(parse(args)?),
        "remove_mod" => remove(parse(args)?),
        "start_game" => start(parse(args)?),
        "wait_for_game" => wait(parse(args)?),
        "stop_game" => parse::<Nothing>(args).and_then(|_| ask(stop)),
        "read_log" => read_log(parse(args)?),
        "diagnose" => parse::<Nothing>(args).and_then(|_| diagnose()),
        _ => Err(format!("Unknown tool {name}")),
    }
}

fn secrets(app: &App) -> Vec<String> {
    app.accounts.list.iter().flat_map(|a| [a.token.clone(), a.refresh.clone()]).filter(|t| t.len() >= 8).collect()
}

fn clean(text: &str, secrets: &[String]) -> String {
    let mut out = crate::share::redact(text, None);
    for secret in secrets {
        out = out.replace(secret, "<hidden>");
    }
    out
}

fn find(app: &App, wanted: &str) -> Result<Profile, String> {
    if let Some(p) = app.profiles.get(wanted) {
        return Ok(p.clone());
    }
    let named: Vec<&Profile> = app.profiles.list.iter().filter(|p| p.name.trim().eq_ignore_ascii_case(wanted.trim())).collect();
    let listed = |list: &[&Profile]| list.iter().map(|p| format!("{} ({})", p.id, p.name)).collect::<Vec<_>>().join(", ");
    match named[..] {
        [one] => Ok(one.clone()),
        [] => Err(format!("There is no profile {wanted}. Profiles: {}", listed(&app.profiles.list.iter().collect::<Vec<_>>()))),
        _ => Err(format!("Several profiles are called {wanted}, use an id: {}", listed(&named))),
    }
}

fn editable(app: &App, wanted: &str) -> Result<Profile, String> {
    let profile = find(app, wanted)?;
    if app.busy_with(&profile.id) {
        return Err(format!("{} is running, stop the game first", profile.name));
    }
    Ok(profile)
}

fn loader_id(p: &Profile) -> &'static str {
    if p.vanilla { "vanilla" } else { p.loader().id() }
}

fn status(app: &mut App) -> Value {
    let hidden = secrets(app);
    let mut out = json!({
        "state": "idle",
        "selected": app.profile().id,
        "session": app.console.session(),
        "error": (!app.info.error.is_empty()).then(|| clean(&app.info.error, &hidden)),
        "last_exit": app.last.as_ref().map(|e| json!({"profile": e.profile, "session": e.session, "code": e.code, "stopped": e.stopped, "seconds": e.seconds})),
    });
    match &app.run {
        Run::Idle => {}
        Run::Preparing { progress, stage, .. } => {
            out["state"] = "preparing".into();
            out["profile"] = app.profile().id.into();
            out["progress"] = ((progress.fraction() * 100.0).round() as i64).into();
            out["stage"] = match stage {
                Stage::Checking => "checking",
                Stage::Downloading => "downloading",
                Stage::Starting => "starting",
            }
            .into();
        }
        Run::Playing { game, profile, started, ready, .. } => {
            out["state"] = "playing".into();
            out["profile"] = profile.as_str().into();
            out["pid"] = game.pid().into();
            out["seconds"] = started.elapsed().as_secs().into();
            out["ready"] = match ready {
                None => "no",
                Some(Ready::Log) => "log",
                Some(Ready::Timer) => "timer",
            }
            .into();
        }
    }
    out
}

fn list_profiles(app: &mut App) -> Value {
    let profiles: Vec<Value> = app
        .profiles
        .list
        .iter()
        .map(|p| json!({"id": p.id, "name": p.name, "minecraft": app.game_of(p), "loader": loader_id(p), "made_by_agent": p.made_by_agent()}))
        .collect();
    json!({"profiles": profiles})
}

fn mod_files(dir: &Path) -> Vec<(PathBuf, String, bool)> {
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .map(|d| d.flatten().map(|e| (e.path(), e.file_name().to_string_lossy().into_owned())).collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .filter(|(_, name)| name.ends_with(".jar") || name.ends_with(".jar.disabled"))
        .map(|(path, name)| {
            let enabled = name.ends_with(".jar");
            (path, name, enabled)
        })
        .collect();
    files.sort_by(|a, b| a.1.cmp(&b.1));
    files
}

fn describe(wanted: String) -> Result<Value, String> {
    let (p, game, folder) = ask(move |app| find(app, &wanted).map(|p| (app.game_of(&p), app.core.paths.profile(&p.id), p)).map(|(g, f, p)| (p, g, f)))??;
    let mods: Vec<Value> = mod_files(&folder.join("mods"))
        .into_iter()
        .map(|(path, file, enabled)| {
            let info = modmeta::read(&path, false);
            json!({"file": file, "enabled": enabled, "id": info.as_ref().map(|i| &i.id), "name": info.as_ref().map(|i| &i.name), "version": info.as_ref().map(|i| &i.version)})
        })
        .collect();
    let commands: Vec<&str> = [(&p.pre_launch, "before launch command"), (&p.post_exit, "after exit command"), (&p.wrapper, "wrapper command"), (&p.env, "environment variables"), (&p.java, "own Java")]
        .into_iter()
        .filter(|(value, _)| !value.trim().is_empty())
        .map(|(_, label)| label)
        .collect();
    Ok(json!({
        "id": p.id,
        "name": p.name,
        "minecraft": game,
        "loader": loader_id(&p),
        "loader_version": p.loader,
        "memory_mb": p.memory,
        "jvm_args": p.jvm_args,
        "server": p.server,
        "cxvisuals": p.uses_client(),
        "made_by_agent": p.made_by_agent(),
        "folder": folder,
        "mods": mods,
        "user_commands": commands,
    }))
}

fn version_like(text: &str) -> bool {
    !text.contains("..") && text.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+'))
}

fn apply(edit: &Edit, p: &mut Profile) -> Result<(), String> {
    if let Some(bad) = [&edit.minecraft, &edit.loader_version].into_iter().flatten().find(|v| !version_like(v.trim())) {
        return Err(format!("{bad} is not a version"));
    }
    let trimmed = |v: &Option<String>| v.as_ref().map(|v| v.trim().to_string());
    let before = (p.game.clone(), p.vanilla, p.loader());
    if let Some(name) = trimmed(&edit.name) {
        if name.is_empty() {
            return Err("A profile needs a name".into());
        }
        p.name = name;
    }
    if let Some(game) = trimmed(&edit.minecraft) {
        p.game = game;
    }
    if let Some(loader) = trimmed(&edit.loader) {
        if !LOADERS.contains(&loader.as_str()) {
            return Err(format!("{loader} is not a loader, use one of {}", LOADERS.join(", ")));
        }
        p.vanilla = loader == "vanilla";
        p.kind = Loader::parse(&loader).id().into();
    }
    if (p.game.clone(), p.vanilla, p.loader()) != before {
        p.loader.clear();
    }
    if let Some(version) = trimmed(&edit.loader_version) {
        p.loader = version;
    }
    if let Some(memory) = edit.memory_mb {
        let max = Machine::get().max_memory().max(1024);
        if memory != 0 && !(512..=max).contains(&memory) {
            return Err(format!("memory_mb must be 0 or between 512 and {max}"));
        }
        p.memory = memory;
    }
    if let Some(args) = trimmed(&edit.jvm_args) {
        p.jvm_args = args;
    }
    if let Some(server) = trimmed(&edit.server) {
        p.server = server;
    }
    if let Some(client) = edit.cxvisuals {
        p.client = client;
    }
    if p.client && !p.uses_client() {
        if edit.cxvisuals == Some(true) {
            return Err("CxVisuals needs the Fabric loader".into());
        }
        p.client = false;
    }
    Ok(())
}

fn check_game(core: &Core, p: &Profile) -> Result<(), String> {
    if p.game.is_empty() {
        return Ok(());
    }
    if let Ok(manifest) = meta::manifest(&core.http, &core.ep, &core.paths) {
        if !manifest.versions.is_empty() && !manifest.versions.iter().any(|v| v.id == p.game) {
            return Err(format!("There is no Minecraft {}", p.game));
        }
    }
    if p.uses_client() && crate::client::supports(&core.http, &core.ep, &core.paths, &p.game) == Some(false) {
        return Err(format!("CxVisuals has no build for Minecraft {}", p.game));
    }
    Ok(())
}

fn show_change(app: &mut App, id: &str, toast: String) {
    app.push_profiles();
    if app.profile().id == id {
        app.push_play();
        app.refresh_mods();
    }
    app.toast(toast);
}

fn create(mut edit: Edit) -> Result<Value, String> {
    if edit.profile.is_some() {
        return Err("create_profile takes a name, not a profile".into());
    }
    if edit.name.is_none() {
        return Err("A profile needs a name".into());
    }
    if edit.loader.is_none() {
        edit.loader = Some(if edit.cxvisuals == Some(true) { "fabric" } else { "vanilla" }.into());
    }
    let mut profile = Profile { source: AGENT.into(), ..Default::default() };
    apply(&edit, &mut profile)?;
    check_game(&ask(|app| app.core.clone())?, &profile)?;
    let id = ask(move |app| {
        profile.glyph = (app.profiles.list.len() % 6) as i32;
        let (id, name) = {
            let added = app.profiles.add(profile);
            (added.id.clone(), added.name.clone())
        };
        app.profiles.save(&app.core.paths);
        show_change(app, &id, format!("Agent created {name}"));
        id
    })?;
    describe(id)
}

fn update(edit: Edit) -> Result<Value, String> {
    let wanted = edit.profile.clone().ok_or("missing field `profile`")?;
    let (core, mut draft) = ask(move |app| editable(app, &wanted).map(|p| (app.core.clone(), p)))??;
    apply(&edit, &mut draft)?;
    if edit.minecraft.is_some() || edit.cxvisuals.is_some() || edit.loader.is_some() {
        check_game(&core, &draft)?;
    }
    let id = draft.id;
    ask(move |app| {
        let mut profile = editable(app, &id)?;
        apply(&edit, &mut profile)?;
        let name = profile.name.clone();
        *app.profiles.get_mut(&id).ok_or("This profile is gone")? = profile;
        app.profiles.save(&app.core.paths);
        show_change(app, &id, format!("Agent changed {name}"));
        if app.profile().id == id {
            app.load_client_info();
        }
        Ok::<_, String>(id)
    })?
    .and_then(describe)
}

fn made_here(profile: &Profile, instead: &str) -> Result<(), String> {
    if profile.made_by_agent() {
        Ok(())
    } else {
        Err(format!("{} was not made by an agent, {instead}", profile.name))
    }
}

fn delete(wanted: String) -> Result<Value, String> {
    let (name, folder) = ask(move |app| {
        let profile = editable(app, &wanted)?;
        made_here(&profile, "only the user can delete it in CxLauncher")?;
        app.drop_profile(&profile.id)?;
        app.toast(format!("Agent deleted {}", profile.name));
        Ok::<_, String>((profile.name, app.core.paths.profile(&profile.id)))
    })??;
    if folder.exists() {
        std::fs::remove_dir_all(&folder).map_err(|e| format!("{name} is gone from the launcher, but its folder {} could not be deleted: {e}", folder.display()))?;
    }
    Ok(json!({"deleted": name}))
}

fn versions(args: Versions) -> Result<Value, String> {
    let core = ask(|app| app.core.clone())?;
    let manifest = meta::manifest(&core.http, &core.ep, &core.paths)?;
    let query = args.query.trim().to_lowercase();
    let found: Vec<&str> = manifest.versions.iter().filter(|v| (args.snapshots || v.kind == "release") && v.id.to_lowercase().contains(&query)).map(|v| v.id.as_str()).take(100).collect();
    Ok(json!({"latest": manifest.latest.release, "versions": found}))
}

fn search(args: Search) -> Result<Value, String> {
    if let Some(loader) = args.loader.as_deref().filter(|l| !LOADERS[..4].contains(l)) {
        return Err(format!("{loader} is not a mod loader, use one of {}", LOADERS[..4].join(", ")));
    }
    if args.minecraft.as_deref().is_some_and(|g| !version_like(g)) {
        return Err("That is not a Minecraft version".into());
    }
    let core = ask(|app| app.core.clone())?;
    let filter = modrinth::Filter { game: args.minecraft, loader: args.loader, ..Default::default() };
    let found = modrinth::search_filtered(&core.http, &core.ep, &args.query, "mod", &filter)?;
    let mods: Vec<Value> = found.hits.iter().map(|h| json!({"id": h.project_id, "slug": h.slug, "title": h.title, "description": h.description, "downloads": h.downloads})).collect();
    Ok(json!({"mods": mods}))
}

struct Busy(String);

impl Drop for Busy {
    fn drop(&mut self) {
        let id = std::mem::take(&mut self.0);
        later(move |app| app.job_done(&id));
    }
}

struct Target {
    core: Core,
    profile: Profile,
    game: String,
    threads: usize,
    _busy: Busy,
}

fn target(wanted: String) -> Result<Target, String> {
    ask(move |app| {
        let profile = editable(app, &wanted)?;
        if profile.vanilla {
            return Err(format!("{} is vanilla and cannot run mods, set a loader first", profile.name));
        }
        app.jobs.push(profile.id.clone());
        Ok(Target { core: app.core.clone(), game: app.game_of(&profile), threads: app.settings.threads as usize, _busy: Busy(profile.id.clone()), profile })
    })?
}

fn announce(target: &Target, toast: String) -> Result<(), String> {
    let id = target.profile.id.clone();
    ask(move |app| show_change(app, &id, toast))
}

fn install(args: Install) -> Result<Value, String> {
    if args.mods.is_empty() || args.mods.iter().any(|m| m.trim().is_empty()) {
        return Err("Name at least one mod".into());
    }
    let target = target(args.profile)?;
    let done = install_into(&target.core, Content::Mod, &target.profile, &target.game, &args.mods, target.threads)?;
    announce(&target, format!("Agent installed {} mods in {}", done.files.len(), target.profile.name))?;
    Ok(json!({"installed": done.files, "already_installed": done.kept, "unavailable": done.missing}))
}

fn add_file(args: AddFile) -> Result<Value, String> {
    let name = args.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if !args.path.is_absolute() || !name.ends_with(".jar") || !bare_name(&name) {
        return Err("path must be an absolute path to a .jar file".into());
    }
    if !args.path.is_file() {
        return Err(format!("There is no file {}", args.path.display()));
    }
    let target = target(args.profile)?;
    let dir = Content::Mod.dir(&target.core, &target.profile.id);
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let dest = dir.join(&name);
    if dest.exists() && std::fs::canonicalize(&dest).ok() == std::fs::canonicalize(&args.path).ok() {
        return Err("That file is already in the profile".into());
    }
    std::fs::copy(&args.path, &dest).map_err(|e| format!("cannot copy {name}: {e}"))?;
    let id = modmeta::read(&dest, false).map(|i| i.id);
    let twins: Vec<String> = mod_files(&dir)
        .into_iter()
        .filter(|(path, file, enabled)| *enabled && *file != name && id.is_some() && modmeta::read(path, false).map(|i| i.id) == id)
        .map(|(_, file, _)| file)
        .collect();
    announce(&target, format!("Agent added {name} to {}", target.profile.name))?;
    Ok(json!({"file": name, "mod_id": id, "also_installed": twins}))
}

fn mod_path(core: &Core, profile: &Profile, file: &str) -> Result<PathBuf, String> {
    if !bare_name(file) || !(file.ends_with(".jar") || file.ends_with(".jar.disabled")) {
        return Err(format!("{file} is not a mod file name"));
    }
    let path = Content::Mod.dir(core, &profile.id).join(file);
    if path.is_file() { Ok(path) } else { Err(format!("{} has no mod file {file}", profile.name)) }
}

fn switch(args: Switch) -> Result<Value, String> {
    ask(move |app| {
        let profile = editable(app, &args.profile)?;
        let path = mod_path(&app.core, &profile, &args.file)?;
        let base = args.file.trim_end_matches(".disabled");
        let name = if args.enabled { base.to_string() } else { format!("{base}.disabled") };
        if name != args.file {
            let to = path.with_file_name(&name);
            if to.exists() {
                return Err(format!("{name} already exists in {}", profile.name));
            }
            std::fs::rename(&path, to).map_err(|e| format!("cannot change {}: {e}", args.file))?;
            show_change(app, &profile.id, format!("Agent turned {base} {}", if args.enabled { "on" } else { "off" }));
        }
        Ok(json!({"file": name}))
    })?
}

fn remove(args: Remove) -> Result<Value, String> {
    ask(move |app| {
        let profile = editable(app, &args.profile)?;
        made_here(&profile, "turn the mod off with set_mod_enabled instead")?;
        let path = mod_path(&app.core, &profile, &args.file)?;
        std::fs::remove_file(path).map_err(|e| format!("cannot remove {}: {e}", args.file))?;
        show_change(app, &profile.id, format!("Agent removed {}", args.file));
        Ok(json!({"removed": args.file}))
    })?
}

fn start(args: Start) -> Result<Value, String> {
    ask(move |app| {
        let profile = find(app, &args.profile)?;
        if !matches!(app.run, Run::Idle) {
            return Err("A game is already running or being prepared, stop it first".into());
        }
        if app.active_account().is_none() {
            return Err("Sign in to CxLauncher first".into());
        }
        if app.installing(&profile.id) {
            return Err(format!("Mods are still being installed in {}", profile.name));
        }
        let (world, server) = (args.world.trim(), args.server.trim());
        if !world.is_empty() && !server.is_empty() {
            return Err("Pass a world or a server, not both".into());
        }
        if !world.is_empty() && !(bare_name(world) && app.core.paths.profile(&profile.id).join("saves").join(world).is_dir()) {
            return Err(format!("{} has no world folder {world}", profile.name));
        }
        let quiet = if crate::mc::fabric::is_legacy_game(&app.game_of(&profile)) { "" } else { NO_POPUPS };
        app.once = Once { jvm_args: format!("{quiet} {}", args.jvm_args).trim().into(), server: server.into(), world: world.into() };
        app.play_profile(&profile.id);
        app.toast(format!("Agent started {}", profile.name));
        Ok(json!({"session": app.console.session() + 1}))
    })?
}

struct Look {
    lines: Vec<(u64, Level, String)>,
    next: u64,
    outcome: Option<&'static str>,
    ready: bool,
    hidden: Vec<String>,
    status: Value,
}

fn look(app: &mut App, session: u64, from: u64) -> Look {
    let current = app.console.session();
    let slice = if current == session { Some(app.console.since(from, usize::MAX, |_, _| true)) } else { None };
    let idle = matches!(app.run, Run::Idle);
    let outcome = if idle && (current < session || app.failed == Some(session)) {
        Some("failed")
    } else if current > session || (current == session && idle) {
        Some("exited")
    } else {
        None
    };
    Look {
        next: slice.as_ref().map_or(from, |s| s.next),
        lines: slice.map(|s| s.lines).unwrap_or_default(),
        outcome,
        ready: current == session && matches!(app.run, Run::Playing { ready: Some(_), .. }),
        hidden: secrets(app),
        status: status(app),
    }
}

fn line_json(n: u64, level: Level, text: String) -> Value {
    let level = match level {
        Level::Info => "info",
        Level::Warn => "warn",
        Level::Error => "error",
        Level::Debug => "debug",
    };
    json!({"n": n, "level": level, "text": text})
}

fn wait(args: Wait) -> Result<Value, String> {
    let pattern = args.pattern.as_deref().map(Regex::new).transpose().map_err(|e| format!("The pattern is not valid: {e}"))?;
    let for_ready = match args.until.as_deref() {
        Some("ready") => true,
        Some("exit") => false,
        None => pattern.is_none(),
        Some(other) => return Err(format!("until must be ready or exit, not {other}")),
    };
    let limit = Duration::from_secs(args.timeout_seconds.unwrap_or(30).clamp(1, 50));
    let started = Instant::now();
    let mut from = args.since;
    loop {
        let (session, since) = (args.session, from);
        let seen = ask(move |app| look(app, session, since))?;
        from = seen.next;
        let done = |outcome: &str, line: Value, next: u64| Ok(json!({"outcome": outcome, "line": line, "next": next, "status": seen.status}));
        if let Some(pattern) = &pattern {
            for (n, level, text) in seen.lines {
                let text = clean(&text, &seen.hidden);
                if pattern.is_match(&text) {
                    return done("matched", line_json(n, level, text), n + 1);
                }
            }
        }
        if let Some(outcome) = seen.outcome {
            return done(outcome, Value::Null, from);
        }
        if for_ready && seen.ready {
            return done("ready", Value::Null, from);
        }
        if started.elapsed() >= limit {
            return done("timeout", Value::Null, from);
        }
        std::thread::sleep(POLL);
    }
}

fn stop(app: &mut App) -> Value {
    let was = match app.run {
        Run::Idle => "idle",
        Run::Preparing { .. } => "preparing",
        Run::Playing { .. } => "playing",
    };
    app.cancel();
    if was != "idle" {
        app.toast("Agent stopped the game");
    }
    json!({"was": was})
}

fn read_log(args: ReadLog) -> Result<Value, String> {
    let wanted = args.level.unwrap_or_else(|| "all".into());
    if !["all", "warn", "error"].contains(&wanted.as_str()) {
        return Err(format!("level must be all, warn or error, not {wanted}"));
    }
    let limit = args.limit.unwrap_or(200).clamp(1, 1000);
    let contains = args.contains.map(|c| c.to_lowercase());
    let (since, session) = (args.since, args.session);
    let (slice, hidden) = ask(move |app| {
        let keep = move |level: Level, _: &str| match wanted.as_str() {
            "warn" => matches!(level, Level::Warn | Level::Error),
            "error" => level == Level::Error,
            _ => true,
        };
        let same = session.is_none_or(|s| s == app.console.session());
        let from = since.filter(|&n| same && n <= app.console.next()).unwrap_or(0);
        (app.console.since(from, usize::MAX, keep), secrets(app))
    })?;
    let shown = |(n, level, text): (u64, Level, String)| {
        let text = clean(&text, &hidden);
        contains.as_ref().is_none_or(|c| text.to_lowercase().contains(c)).then_some((n, level, text))
    };
    let mut next = slice.next;
    let mut lines: Vec<_> = if since.is_some() {
        let mut found: Vec<_> = slice.lines.into_iter().filter_map(shown).take(limit + 1).collect();
        if found.len() > limit {
            next = found.pop().map_or(next, |l| l.0);
        }
        found
    } else {
        let mut found: Vec<_> = slice.lines.into_iter().rev().filter_map(shown).take(limit).collect();
        found.reverse();
        found
    };
    let lines: Vec<Value> = lines.drain(..).map(|(n, level, text)| line_json(n, level, text)).collect();
    Ok(json!({"session": slice.session, "lines": lines, "next": next, "missed": slice.missed}))
}

fn newest_report(dir: &Path, since: u64) -> Option<(String, String)> {
    let written = |e: &std::fs::DirEntry| e.metadata().and_then(|m| m.modified()).ok()?.duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs());
    let (_, path) = std::fs::read_dir(dir).ok()?.flatten().filter_map(|e| Some((written(&e)?, e.path()))).filter(|(t, p)| *t >= since && p.is_file()).max()?;
    let text = String::from_utf8_lossy(&std::fs::read(&path).ok()?).into_owned();
    Some((path.to_string_lossy().into_owned(), text))
}

fn diagnose() -> Result<Value, String> {
    let (lines, report_dir, status, hidden) = ask(|app| {
        if app.failed.is_some() {
            return (Vec::new(), None, status(app), secrets(app));
        }
        let id = match &app.run {
            Run::Playing { profile, .. } => Some(profile.clone()),
            _ => app.last.as_ref().map(|e| e.profile.clone()),
        };
        let played = id.and_then(|id| app.profiles.get(&id).map(|p| (app.core.paths.profile(&id).join("crash-reports"), p.last_played)));
        (app.console.since(0, usize::MAX, |_, _| true).lines, played, status(app), secrets(app))
    })?;
    let report = report_dir.and_then(|(dir, since)| newest_report(&dir, since));
    let recent = lines[lines.len().saturating_sub(4000)..].iter().map(|(_, _, t)| t.as_str());
    let causes: Vec<Value> = crate::crash::analyze(recent.chain(report.iter().flat_map(|(_, t)| t.lines())))
        .into_iter()
        .map(|f| json!({"title": f.title, "advice": clean(&f.advice, &hidden)}))
        .collect();
    let mut errors: Vec<Value> = lines.iter().rev().filter(|(_, l, _)| *l == Level::Error).take(40).map(|(n, l, t)| line_json(*n, *l, clean(t, &hidden))).collect();
    errors.reverse();
    let report = report.map(|(file, text)| json!({"file": file, "text": clean(&text, &hidden).chars().take(REPORT_LIMIT).collect::<String>()}));
    Ok(json!({"causes": causes, "errors": errors, "crash_report": report, "status": status}))
}

#[cfg(test)]
pub(crate) mod bench {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::rc::Rc;
    use std::sync::{Mutex, MutexGuard, PoisonError};
    use std::thread::JoinHandle;

    static QUEUE: Mutex<VecDeque<Job>> = Mutex::new(VecDeque::new());
    static TURN: Mutex<()> = Mutex::new(());

    pub fn push(job: Job) {
        QUEUE.lock().unwrap_or_else(PoisonError::into_inner).push_back(job);
    }

    fn pop() -> Option<Job> {
        QUEUE.lock().unwrap_or_else(PoisonError::into_inner).pop_front()
    }

    pub struct Bench {
        done: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
        _turn: MutexGuard<'static, ()>,
    }

    impl Bench {
        pub fn new(core: Core) -> Bench {
            let turn = TURN.lock().unwrap_or_else(PoisonError::into_inner);
            QUEUE.lock().unwrap_or_else(PoisonError::into_inner).clear();
            let done = Arc::new(AtomicBool::new(false));
            let stop = done.clone();
            let thread = std::thread::spawn(move || {
                let app = Rc::new(RefCell::new(App::build(Default::default(), core, Default::default())));
                while !stop.load(Ordering::SeqCst) {
                    while let Some(job) = pop() {
                        job(&mut app.borrow_mut());
                    }
                    if !matches!(app.borrow().run, Run::Idle) {
                        app.borrow_mut().tick();
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            });
            Bench { done, thread: Some(thread), _turn: turn }
        }

        pub fn call(&self, tool: &str, args: Value) -> Result<Value, String> {
            super::call(tool, &args)
        }

        pub fn with<T: Send + 'static>(&self, f: impl FnOnce(&mut App) -> T + Send + 'static) -> T {
            ask(f).unwrap()
        }
    }

    impl Drop for Bench {
        fn drop(&mut self) {
            self.done.store(true, Ordering::SeqCst);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::bench::Bench;
    use super::*;
    use crate::auth::{offline_account, Account};
    use crate::mc::Endpoints;
    use crate::net::Http;
    use crate::paths::Paths;

    fn folder() -> PathBuf {
        std::env::temp_dir().join(format!("cxl-agent-{}", fastrand::u64(..)))
    }

    fn core() -> Core {
        Core { http: Http::direct(), ep: Endpoints::local("http://127.0.0.1:9"), paths: Paths::new(folder()) }
    }

    fn offline(name: &str) -> Account {
        offline_account(name).unwrap()
    }

    fn fabric(bench: &Bench) -> String {
        bench.call("create_profile", json!({"name": "T", "loader": "fabric"})).unwrap()["id"].as_str().unwrap().to_string()
    }

    fn mod_jar(file: &str, id: &str) -> PathBuf {
        let dir = folder();
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(file);
        modmeta::write_jar(&path, &[("fabric.mod.json", format!(r#"{{"id": "{id}", "version": "1"}}"#).as_bytes())]);
        path
    }

    #[test]
    fn asks_the_app_and_gets_an_answer() {
        let bench = Bench::new(core());
        assert_eq!(bench.with(|app| app.profiles.list.len()), 1);
    }

    #[test]
    fn a_call_that_gave_up_never_runs_later() {
        let ran = Arc::new(AtomicBool::new(false));
        let seen = ran.clone();
        let (job, rx, claimed) = guarded(move |_| seen.store(true, Ordering::SeqCst));
        assert!(settle(rx, &claimed, Duration::from_millis(20)).unwrap_err().contains("busy"));
        Bench::new(core()).with(move |app| job(app));
        assert!(!ran.load(Ordering::SeqCst));
    }

    #[test]
    fn every_listed_tool_is_known() {
        let bench = Bench::new(core());
        for tool in crate::mcp::tools::list() {
            let result = bench.call(tool["name"].as_str().unwrap(), json!({"no_such_field": 1}));
            assert!(result.unwrap_err().contains("no_such_field"), "{}", tool["name"]);
        }
    }

    #[test]
    fn only_touches_what_an_agent_made() {
        let bench = Bench::new(core());
        let id = fabric(&bench);
        assert_eq!(bench.call("get_profile", json!({"profile": id})).unwrap()["made_by_agent"], true);
        assert!(bench.call("delete_profile", json!({"profile": "minecraft"})).unwrap_err().contains("not made by an agent"));
        assert!(bench.call("remove_mod", json!({"profile": "minecraft", "file": "a.jar"})).unwrap_err().contains("not made by an agent"));
        assert_eq!(bench.call("delete_profile", json!({"profile": id})).unwrap()["deleted"], "T");
    }

    #[test]
    fn a_copy_the_user_makes_is_theirs() {
        let bench = Bench::new(core());
        let id = fabric(&bench);
        bench.with(move |app| app.duplicate_profile(&id));
        assert_eq!(bench.with(|app| app.profiles.list.last().map(|p| (p.name.clone(), p.made_by_agent()))), Some(("T (copy)".into(), false)));
    }

    #[test]
    fn refuses_fields_that_run_programs() {
        let bench = Bench::new(core());
        for key in ["pre_launch", "post_exit", "wrapper", "env", "java"] {
            assert!(bench.call("update_profile", json!({"profile": "minecraft", key: "x"})).unwrap_err().contains(key));
        }
    }

    #[test]
    fn names_user_commands_without_showing_them() {
        let bench = Bench::new(core());
        bench.with(|app| app.profiles.list[0].env = "KEY=hidden".into());
        let p = bench.call("get_profile", json!({"profile": "Minecraft"})).unwrap();
        assert_eq!(p["user_commands"], json!(["environment variables"]));
        assert!(!p.to_string().contains("hidden"));
    }

    #[test]
    fn changes_settings_and_drops_a_loader_version_that_no_longer_fits() {
        let bench = Bench::new(core());
        let id = fabric(&bench);
        let set = |args: Value| bench.call("update_profile", args);
        assert_eq!(set(json!({"profile": id, "loader_version": "0.19.3", "jvm_args": "-Da=1"})).unwrap()["loader_version"], "0.19.3");
        let changed = set(json!({"profile": id, "loader": "quilt"})).unwrap();
        assert_eq!((&changed["loader"], &changed["loader_version"], &changed["jvm_args"]), (&json!("quilt"), &json!(""), &json!("-Da=1")));
        assert!(set(json!({"profile": id, "cxvisuals": true})).unwrap_err().contains("Fabric"));
        assert!(set(json!({"profile": id, "loader": "nope"})).is_err());
        assert!(set(json!({"profile": id, "loader_version": "1/../../x"})).unwrap_err().contains("not a version"));
        assert!(set(json!({"profile": id, "memory_mb": 5})).is_err());
    }

    #[test]
    fn copies_a_local_jar_and_reports_a_second_copy() {
        let bench = Bench::new(core());
        let id = fabric(&bench);
        let add = |path: Value| bench.call("add_mod_file", json!({"profile": id, "path": path}));
        add(json!(mod_jar("a-1.0.jar", "a"))).unwrap();
        let r = add(json!(mod_jar("a-1.1.jar", "a"))).unwrap();
        assert_eq!((&r["mod_id"], &r["also_installed"]), (&json!("a"), &json!(["a-1.0.jar"])));
        assert!(add(json!("a.jar")).is_err());
        assert!(bench.call("add_mod_file", json!({"profile": "minecraft", "path": mod_jar("b.jar", "b")})).unwrap_err().contains("vanilla"));
        let off = bench.call("set_mod_enabled", json!({"profile": id, "file": "a-1.0.jar", "enabled": false})).unwrap();
        assert_eq!(off["file"], "a-1.0.jar.disabled");
        assert!(bench.call("set_mod_enabled", json!({"profile": id, "file": "../x.jar", "enabled": false})).is_err());
        assert_eq!(bench.call("get_profile", json!({"profile": id})).unwrap()["mods"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn will_not_start_without_an_account_or_during_an_install() {
        let bench = Bench::new(core());
        assert_eq!(bench.call("start_game", json!({"profile": "minecraft"})).unwrap_err(), "Sign in to CxLauncher first");
        bench.with(|app| {
            app.accounts.list.push(offline("Tester"));
            app.jobs.push("minecraft".into());
        });
        assert!(bench.call("start_game", json!({"profile": "minecraft"})).unwrap_err().contains("still being installed"));
        bench.with(|app| app.job_done("minecraft"));
        assert!(bench.call("start_game", json!({"profile": "minecraft", "world": "../x"})).unwrap_err().contains("no world folder"));
    }

    #[test]
    fn a_failed_start_forgets_its_one_run_options() {
        let bench = Bench::new(core());
        bench.with(|app| app.accounts.list.push(offline("Tester")));
        let session = bench.call("start_game", json!({"profile": "minecraft", "jvm_args": "-Dx=1", "server": "test"})).unwrap()["session"].clone();
        let r = bench.call("wait_for_game", json!({"session": session})).unwrap();
        assert_eq!(r["outcome"], "failed", "{r}");
        assert!(r["status"]["error"].is_string(), "{r}");
        assert_eq!(bench.with(|app| app.once.clone()), Once::default());
        bench.with(|app| app.console.push(Level::Error, "java.lang.OutOfMemoryError".into()));
        assert_eq!(bench.call("diagnose", Value::Null).unwrap()["causes"], json!([]));
    }

    #[test]
    fn a_world_choice_does_not_outlive_the_sign_in_sheet() {
        let bench = Bench::new(core());
        bench.with(|app| {
            app.once.world = "New World".into();
            app.play(false);
        });
        assert_eq!(bench.with(|app| app.once.clone()), Once::default());
    }

    #[test]
    fn hides_tokens_in_the_log() {
        let bench = Bench::new(core());
        bench.with(|app| {
            app.accounts.list.push(Account { token: "very-secret-token".into(), ..offline("Tester") });
            app.console.push(Level::Error, "oops very-secret-token".into());
        });
        let log = bench.call("read_log", json!({"level": "error"})).unwrap();
        assert_eq!(log["lines"][0]["text"], "oops <hidden>");
        assert_eq!(bench.call("read_log", json!({"contains": "very-secret"})).unwrap()["lines"], json!([]));
    }

    #[test]
    fn reads_the_log_in_steps() {
        let bench = Bench::new(core());
        bench.with(|app| (0..5).for_each(|i| app.console.push(if i % 2 == 0 { Level::Warn } else { Level::Info }, format!("line {i}"))));
        let read = |args: Value| bench.call("read_log", args).unwrap();
        let first = read(json!({"since": 0, "limit": 2, "level": "warn"}));
        assert_eq!((first["lines"][1]["n"].as_u64(), first["next"].as_u64()), (Some(2), Some(4)));
        let rest = read(json!({"since": first["next"], "level": "warn"}));
        assert_eq!((rest["lines"][0]["n"].as_u64(), rest["next"].as_u64()), (Some(4), Some(5)));
        assert_eq!(read(json!({"limit": 1}))["lines"][0]["text"], "line 4");
        assert_eq!(read(json!({"since": 900}))["lines"].as_array().unwrap().len(), 5);
        assert_eq!(read(json!({"since": 4, "session": 7}))["lines"].as_array().unwrap().len(), 5);
    }
}
