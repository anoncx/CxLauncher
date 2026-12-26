use crate::download::{Hash, Job};
use crate::mc::meta::cached_json;
use crate::mc::{modmeta, Endpoints};
use crate::net::Http;
use crate::paths::Paths;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const GAME: &str = "26.3";
pub const NAME: &str = "CxVisuals";
pub const JAVA_MAJOR: u32 = 25;
pub const JAVA_COMPONENT: &str = "java-runtime-epsilon";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Requirement {
    pub project: String,
    pub version: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Manifest {
    pub name: String,
    pub version: String,
    pub minecraft: String,
    pub loader: Option<String>,
    pub file: String,
    pub url: Option<String>,
    pub size: Option<u64>,
    pub sha1: Option<String>,
    pub sha256: Option<String>,
    pub requires: Vec<Requirement>,
    pub notes: Vec<String>,
    pub published: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Client {
    pub name: String,
    pub version: String,
    pub minecraft: String,
    pub loader: Option<String>,
    pub jar: PathBuf,
    pub job: Option<Job>,
    pub requires: Vec<Requirement>,
    pub local: bool,
}

fn default_requires() -> Vec<Requirement> {
    vec![Requirement { project: "fabric-api".into(), version: None }]
}

fn requires_for(game: &str) -> Vec<Requirement> {
    if crate::mc::fabric::is_legacy_game(game) {
        vec![Requirement { project: "legacy-fabric-api".into(), version: None }]
    } else {
        default_requires()
    }
}

fn valid_file(name: &str) -> bool {
    !name.is_empty() && name.ends_with(".jar") && !name.starts_with('.') && !name.contains(['/', '\\'])
}

fn valid_game(game: &str) -> bool {
    !game.is_empty() && game.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

pub fn manifest(http: &Http, ep: &Endpoints, paths: &Paths, game: &str) -> Result<Manifest, String> {
    if !valid_game(game) {
        return Err(format!("{game} is not a Minecraft version"));
    }
    cached_json(http, &format!("{}?mc={game}", ep.client), &paths.meta().join(format!("client-{game}.json")))
}

fn verdict(result: &Result<Manifest, String>) -> Option<bool> {
    match result {
        Ok(_) => Some(true),
        Err(e) if e.contains("answered 404") => Some(false),
        Err(_) => None,
    }
}

pub fn supports(http: &Http, ep: &Endpoints, paths: &Paths, game: &str) -> Option<bool> {
    verdict(&manifest(http, ep, paths, game))
}

pub fn from_cloud(http: &Http, ep: &Endpoints, paths: &Paths, game: &str) -> Result<Client, String> {
    let m = manifest(http, ep, paths, game).map_err(|e| format!("cannot get {NAME} for Minecraft {game}: {e}"))?;
    if !valid_file(&m.file) {
        return Err(format!("the {NAME} cloud sent a bad file name"));
    }
    let url = m.url.clone().filter(|u| !u.is_empty()).unwrap_or_else(|| format!("{}/{}", ep.client.trim_end_matches('/'), m.file));
    let jar = paths.managed("cxvisuals").join(&m.file);
    let mut job = Job::new(url, jar.clone()).size(m.size);
    job.hash = match (&m.sha1, &m.sha256) {
        (Some(s), _) if !s.is_empty() => Some(Hash::Sha1(s.to_ascii_lowercase())),
        (_, Some(s)) if !s.is_empty() => Some(Hash::Sha256(s.to_ascii_lowercase())),
        _ => None,
    };
    Ok(Client {
        name: Some(m.name).filter(|n| !n.is_empty()).unwrap_or_else(|| NAME.into()),
        version: m.version,
        minecraft: Some(m.minecraft).filter(|v| !v.is_empty()).unwrap_or_else(|| GAME.into()),
        loader: m.loader.filter(|l| !l.is_empty()),
        jar,
        job: Some(job),
        requires: if m.requires.is_empty() { default_requires() } else { m.requires },
        local: false,
    })
}

const LEGACY_API_GROUP: &str = "net.legacyfabric.legacy-fabric-api";

fn valid_coord(part: &str) -> bool {
    !part.is_empty() && !part.starts_with('.') && part.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+'))
}

fn tag<'a>(block: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("<{name}>");
    let start = block.find(&open)? + open.len();
    let end = block[start..].find(&format!("</{name}>"))? + start;
    Some(block[start..end].trim())
}

fn legacy_api_modules(pom: &str) -> Vec<(String, String)> {
    let deps = pom.find("<dependencies>").map_or("", |i| &pom[i..]);
    deps.split("<dependency>")
        .skip(1)
        .filter_map(|block| {
            let block = block.split("<exclusions>").next().unwrap_or(block);
            let artifact = tag(block, "artifactId")?;
            let version = tag(block, "version")?;
            let scope = tag(block, "scope").unwrap_or("compile");
            (tag(block, "groupId")? == LEGACY_API_GROUP && matches!(scope, "compile" | "runtime") && valid_coord(artifact) && valid_coord(version))
                .then(|| (artifact.to_string(), version.to_string()))
        })
        .collect()
}

fn newest_legacy_api(metadata: &str, game: &str) -> Option<String> {
    let suffix = format!("+{game}");
    let key = |v: &str| v.trim_end_matches(&suffix).split('.').map(|p| p.parse::<u32>().unwrap_or(0)).collect::<Vec<_>>();
    metadata
        .split("<version>")
        .skip(1)
        .filter_map(|chunk| chunk.split("</version>").next())
        .map(str::trim)
        .filter(|v| v.ends_with(&suffix) && valid_coord(v))
        .max_by_key(|v| key(v))
        .map(str::to_string)
}

pub fn legacy_api_version(http: &Http, ep: &Endpoints, paths: &Paths, game: &str) -> Result<String, String> {
    let url = format!("{}/net/legacyfabric/legacy-fabric-api/legacy-fabric-api/maven-metadata.xml", ep.legacy_fabric_maven.trim_end_matches('/'));
    let cache = paths.meta().join("legacy-fabric-api-metadata.xml");
    let text = match http.text(&url) {
        Ok(text) => {
            let _ = crate::paths::write_atomic(&cache, text.as_bytes());
            text
        }
        Err(online) => std::fs::read_to_string(&cache).map_err(|_| format!("cannot list Legacy Fabric API versions: {online}"))?,
    };
    newest_legacy_api(&text, game).ok_or(format!("Legacy Fabric API is not out for Minecraft {game}"))
}

pub fn legacy_api_jobs(http: &Http, ep: &Endpoints, paths: &Paths, version: &str) -> Result<Vec<Job>, String> {
    if !valid_coord(version) {
        return Err(format!("{version} is not a Legacy Fabric API version"));
    }
    let maven = ep.legacy_fabric_maven.trim_end_matches('/');
    let url = |artifact: &str, version: &str, ext: &str| {
        let v = version.replace('+', "%2B");
        format!("{maven}/net/legacyfabric/legacy-fabric-api/{artifact}/{v}/{artifact}-{v}.{ext}")
    };
    let cache = paths.meta().join(format!("legacy-fabric-api-{version}.pom"));
    let pom = match http.text(&url("legacy-fabric-api", version, "pom")) {
        Ok(text) => {
            let _ = crate::paths::write_atomic(&cache, text.as_bytes());
            text
        }
        Err(online) => std::fs::read_to_string(&cache).map_err(|_| format!("cannot get Legacy Fabric API {version}: {online}"))?,
    };
    let mut modules = legacy_api_modules(&pom);
    if modules.is_empty() {
        return Err(format!("Legacy Fabric API {version} lists no modules"));
    }
    modules.insert(0, ("legacy-fabric-api".into(), version.into()));
    let dir = paths.managed("legacy-fabric-api");
    let jobs: Vec<Job> = std::thread::scope(|scope| {
        let handles: Vec<_> = modules
            .iter()
            .map(|(artifact, v)| {
                let jar = url(artifact, v, "jar");
                let path = dir.join(format!("{artifact}-{v}.jar"));
                scope.spawn(move || {
                    let sha1 = http.text(&format!("{jar}.sha1")).ok().and_then(|t| t.split_whitespace().next().map(str::to_ascii_lowercase));
                    Job::new(jar, path).sha1(sha1.as_deref())
                })
            })
            .collect();
        handles.into_iter().filter_map(|h| h.join().ok()).collect()
    });
    if jobs.len() != modules.len() {
        return Err(format!("cannot plan Legacy Fabric API {version}"));
    }
    Ok(jobs)
}

pub fn from_jar(jar: PathBuf) -> Result<Client, String> {
    let info = modmeta::read(&jar, false).ok_or(format!("{} is not a Fabric mod", jar.display()))?;
    let minecraft = modmeta::game_version(&info.minecraft).unwrap_or_else(|| GAME.into());
    Ok(Client {
        name: info.name,
        version: info.version,
        requires: requires_for(&minecraft),
        minecraft,
        loader: None,
        jar,
        job: None,
        local: true,
    })
}

pub fn local_build(jar: Option<&Path>, game: &str) -> Result<Option<Client>, String> {
    let Some(jar) = jar else { return Ok(None) };
    Ok(Some(from_jar(jar.to_path_buf())?).filter(|c| c.minecraft == game))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn game_versions_are_checked_before_they_reach_a_path_or_url() {
        assert!(valid_game("26.3") && valid_game("1.21.11") && valid_game("26.4-snapshot-1"));
        assert!(!valid_game("") && !valid_game("../x") && !valid_game("26.3?x=1") && !valid_game("a/b"));
    }

    #[test]
    fn tells_missing_builds_from_network_trouble() {
        assert_eq!(verdict(&Ok(Manifest::default())), Some(true));
        assert_eq!(verdict(&Err("visuals.cxiy.dev answered 404".into())), Some(false));
        assert_eq!(verdict(&Err("you seem to be offline".into())), None);
    }

    #[test]
    fn picks_the_newest_legacy_api_for_the_game() {
        let xml = "<metadata><versioning><versions><version>1.9.0+1.8.9</version><version>1.13.5+1.8.9</version><version>1.13.10+1.12.2</version><version>1.13.4+1.8.9</version></versions></versioning></metadata>";
        assert_eq!(newest_legacy_api(xml, "1.8.9").as_deref(), Some("1.13.5+1.8.9"));
        assert_eq!(newest_legacy_api(xml, "1.12.2").as_deref(), Some("1.13.10+1.12.2"));
        assert_eq!(newest_legacy_api(xml, "1.7.10"), None);
    }

    #[test]
    fn local_builds_need_the_api_of_their_game() {
        assert_eq!(requires_for("1.8.9")[0].project, "legacy-fabric-api");
        assert_eq!(requires_for("26.3")[0].project, "fabric-api");
    }

    #[test]
    fn lists_legacy_api_modules_from_the_pom() {
        let pom = r#"<project><groupId>net.legacyfabric.legacy-fabric-api</groupId><artifactId>legacy-fabric-api</artifactId><version>1.13.5+1.8.9</version>
            <dependencies>
              <dependency><groupId>net.legacyfabric.legacy-fabric-api</groupId><artifactId>legacy-fabric-keybindings-api-v1</artifactId><version>1.1.2+1.8.9</version><scope>compile</scope>
                <exclusions><exclusion><groupId>net.legacyfabric.legacy-fabric-api</groupId><artifactId>*</artifactId></exclusion></exclusions></dependency>
              <dependency><groupId>net.legacyfabric.legacy-fabric-api</groupId><artifactId>legacy-fabric-keybindings-api-v1-common</artifactId><version>1.1.2</version><scope>compile</scope></dependency>
              <dependency><groupId>org.other</groupId><artifactId>lib</artifactId><version>1</version></dependency>
              <dependency><groupId>net.legacyfabric.legacy-fabric-api</groupId><artifactId>legacy-fabric-test</artifactId><version>1</version><scope>test</scope></dependency>
              <dependency><groupId>net.legacyfabric.legacy-fabric-api</groupId><artifactId>../evil</artifactId><version>1</version></dependency>
            </dependencies></project>"#;
        assert_eq!(
            legacy_api_modules(pom),
            vec![
                ("legacy-fabric-keybindings-api-v1".to_string(), "1.1.2+1.8.9".to_string()),
                ("legacy-fabric-keybindings-api-v1-common".to_string(), "1.1.2".to_string()),
            ]
        );
        assert!(legacy_api_modules("<project></project>").is_empty());
    }

    #[test]
    fn checks_file_names() {
        assert!(valid_file("cxvisuals-0.1.0+26.2.jar"));
        assert!(!valid_file("../cxvisuals.jar"));
        assert!(!valid_file("a/b.jar"));
        assert!(!valid_file("cxvisuals.exe"));
    }

    #[test]
    fn reads_published_manifest() {
        let m: Manifest = serde_json::from_str(
            r#"{"name": "CxVisuals", "version": "0.1.0+26.2", "minecraft": "26.2", "loader": "0.19.3", "file": "cxvisuals-0.1.0+26.2.jar",
                "size": 7, "sha1": "78f030564d7efdbd189214ec651878610c27aec2", "sha256": "4f9d", "requires": [{"project": "fabric-api", "version": "0.154.2+26.2"}],
                "notes": ["Added Signal effect - Shaders"], "published": "2026-10-08T08:21:54+00:00"}"#,
        )
        .unwrap();
        assert_eq!(m.requires[0].project, "fabric-api");
        assert_eq!(m.requires[0].version.as_deref(), Some("0.154.2+26.2"));
        assert_eq!(m.loader.as_deref(), Some("0.19.3"));
        assert_eq!(m.notes.len(), 1);
    }

    #[test]
    fn reads_manifest_defaults() {
        let m: Manifest = serde_json::from_str(r#"{"version": "0.1.0+26.2", "minecraft": "26.2", "file": "cxvisuals.jar", "sha1": "AB"}"#).unwrap();
        assert!(m.requires.is_empty());
        assert_eq!(m.sha1.as_deref(), Some("AB"));
    }
}
