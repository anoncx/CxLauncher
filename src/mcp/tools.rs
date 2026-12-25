use serde_json::{json, Value};

fn tool(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": {"type": "object", "properties": properties, "required": required, "additionalProperties": false}
    })
}

fn text(description: &str) -> Value {
    json!({"type": "string", "description": description})
}

fn flag(description: &str) -> Value {
    json!({"type": "boolean", "description": description})
}

fn number(description: &str, minimum: u64) -> Value {
    json!({"type": "integer", "minimum": minimum, "description": description})
}

fn choice(description: &str, options: &[&str]) -> Value {
    json!({"type": "string", "enum": options, "description": description})
}

fn profile() -> Value {
    text("Profile id or name")
}

fn settings() -> Value {
    json!({
        "name": text("Name shown in the launcher"),
        "minecraft": text("Minecraft version such as 1.21.11. Empty means the latest release"),
        "loader": choice("Mod loader. vanilla cannot run mods", &["fabric", "quilt", "forge", "neoforge", "vanilla"]),
        "loader_version": text("Exact loader version. Empty means the newest that fits"),
        "memory_mb": number("Memory for the game in MB. 0 means the launcher default", 0),
        "jvm_args": text("Extra Java arguments kept in the profile"),
        "server": text("Server address to join on every start. Empty for none"),
        "cxvisuals": flag("Add the CxVisuals client. Needs Fabric")
    })
}

pub fn list() -> Vec<Value> {
    let mut edit = settings();
    edit["profile"] = profile();
    vec![
        tool("launcher_status", "Shows whether the launcher is idle, preparing or playing, the session number, the last error and the last exit code.", json!({}), &[]),
        tool("list_profiles", "Lists all profiles with their id, Minecraft version and loader.", json!({}), &[]),
        tool("get_profile", "Shows the settings, folder and mods of one profile.", json!({"profile": profile()}), &["profile"]),
        tool("create_profile", "Creates a profile with its own game folder. Without a loader it is vanilla, so pass one to use mods.", settings(), &["name"]),
        tool("update_profile", "Changes settings of a profile. Fields you leave out stay as they are. Refused while the profile is running.", edit, &["profile"]),
        tool("delete_profile", "Deletes a profile and its worlds. Works only on profiles created with create_profile.", json!({"profile": profile()}), &["profile"]),
        tool(
            "list_minecraft_versions",
            "Lists Minecraft versions, newest first, at most 100.",
            json!({"snapshots": flag("Include snapshots and old versions"), "query": text("Only versions that contain this text")}),
            &[],
        ),
        tool(
            "search_mods",
            "Searches Modrinth for mods.",
            json!({"query": text("What to search for"), "minecraft": text("Only mods for this Minecraft version"), "loader": choice("Only mods for this loader", &["fabric", "quilt", "forge", "neoforge"])}),
            &["query"],
        ),
        tool(
            "install_mods",
            "Installs mods from Modrinth into a profile together with the mods they need. Mods made for another Minecraft version or loader are replaced. already_installed lists files that were kept, a name ending in .disabled is turned off.",
            json!({"profile": profile(), "mods": {"type": "array", "items": {"type": "string"}, "minItems": 1, "description": "Modrinth ids or slugs, such as sodium"}}),
            &["profile", "mods"],
        ),
        tool(
            "add_mod_file",
            "Copies a mod jar from this PC into a profile, for example a build you want to test. A file with the same name is replaced. also_installed lists other jars of the same mod, which you should turn off.",
            json!({"profile": profile(), "path": text("Absolute path to the .jar file")}),
            &["profile", "path"],
        ),
        tool(
            "set_mod_enabled",
            "Turns a mod on or off without deleting it. The file name changes, use the returned one from then on.",
            json!({"profile": profile(), "file": text("File name from get_profile"), "enabled": flag("true to load the mod")}),
            &["profile", "file", "enabled"],
        ),
        tool(
            "remove_mod",
            "Deletes a mod file. Works only in profiles created with create_profile, use set_mod_enabled in others.",
            json!({"profile": profile(), "file": text("File name from get_profile")}),
            &["profile", "file"],
        ),
        tool(
            "start_game",
            "Starts Minecraft with a profile and returns at once with a session number. The first start of a version downloads it, which can take minutes. Follow it with wait_for_game. One game runs at a time. Error windows that need a click are turned off on Minecraft 1.14 and newer.",
            json!({
                "profile": profile(),
                "jvm_args": text("Extra Java arguments for this run only"),
                "world": text("Folder name of a world to open directly, for this run only. Minecraft 1.20 and newer"),
                "server": text("Server address to join, for this run only")
            }),
            &["profile"],
        ),
        tool(
            "wait_for_game",
            "Waits for the game and returns an outcome: ready, matched, exited, failed (it never started) or timeout. After a timeout call it again. With a pattern and no until, only a matching log line or the end of the game stops the wait. ready is an estimate: status.ready says log when a known line appeared, and timer when 25 seconds passed.",
            json!({
                "session": number("Session number from start_game", 1),
                "until": choice("What to wait for. Without a pattern the default is ready", &["ready", "exit"]),
                "pattern": text("Regular expression to find in the log"),
                "since": number("First log line to check for the pattern. Default 0", 0),
                "timeout_seconds": {"type": "integer", "minimum": 1, "maximum": 50, "description": "Default 30"}
            }),
            &["session"],
        ),
        tool("stop_game", "Stops the running game or cancels its preparation. The game is closed at once and does not save first.", json!({}), &[]),
        tool(
            "read_log",
            "Reads the game log of the current or last session. Without since it returns the newest lines. Pass next back as since to continue.",
            json!({
                "since": number("Number of the first line to read", 0),
                "session": number("Session that since belongs to. If a newer session is running, reading starts at its first line", 0),
                "limit": {"type": "integer", "minimum": 1, "maximum": 1000, "description": "Default 200"},
                "level": choice("warn includes errors. Default all", &["all", "warn", "error"]),
                "contains": text("Only lines with this text, ignoring case")
            }),
            &[],
        ),
        tool("diagnose", "Explains the last session: known crash causes, the last errors and the crash report if there is one.", json!({}), &[]),
    ]
}

pub fn known(name: &str) -> bool {
    list().iter().any(|t| t["name"] == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_tool_has_a_closed_schema() {
        let tools = list();
        let names: std::collections::HashSet<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!((tools.len(), names.len()), (17, 17));
        for t in &tools {
            assert!(!t["description"].as_str().unwrap().is_empty());
            assert_eq!(t["inputSchema"]["type"], "object");
            assert_eq!(t["inputSchema"]["additionalProperties"], false);
            for key in t["inputSchema"]["required"].as_array().unwrap() {
                assert!(t["inputSchema"]["properties"].get(key.as_str().unwrap()).is_some(), "{key}");
            }
        }
    }
}
