//! Merge project hooks on behalf of the Codex kit installer.

use std::fmt;
use std::fs::{self, Metadata, OpenOptions, Permissions};
use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value, json};

const TEMPLATE: &str = include_str!("../kits/codex/hooks.json");

pub fn run(args: &[String]) -> ExitCode {
    let [mode, path] = args else {
        return usage_error();
    };
    let remove = match mode.as_str() {
        "add" => false,
        "remove" => true,
        _ => return usage_error(),
    };
    match install(Path::new(path), remove) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("[agentdash] {path}: {err}");
            ExitCode::FAILURE
        }
    }
}

fn usage_error() -> ExitCode {
    eprintln!("Usage: agentdash install-codex-hooks add|remove <hooks.json>");
    ExitCode::from(2)
}

fn install(path: &Path, remove: bool) -> io::Result<()> {
    let dir = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if metadata(dir)?.is_some_and(|meta| !meta.is_dir()) {
        return Err(io::Error::other(
            "hook directory must be a regular directory",
        ));
    }
    let existing = read_hooks(path)?;
    if remove && existing.is_none() {
        return Ok(());
    }
    let mut config: Value = match &existing {
        Some((bytes, _)) => serde_json::from_slice::<HookJson>(bytes)?.0,
        None => json!({}),
    };
    let original = config.clone();
    merge(&mut config, remove).map_err(io::Error::other)?;
    if config == original {
        return Ok(());
    }
    let mut updated = serde_json::to_vec_pretty(&config)?;
    updated.push(b'\n');
    let permissions = existing.as_ref().map(|(_, permissions)| permissions);
    if permissions.is_some_and(Permissions::readonly) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "hook file is read-only",
        ));
    }
    fs::create_dir_all(dir)?;
    replace(path, dir, &updated, existing.as_ref())
}

/// `Value` accepts duplicate keys by silently replacing earlier entries.
/// Reject such files before a merge can discard any pre-existing content.
struct HookJson(Value);

impl<'de> Deserialize<'de> for HookJson {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(HookJsonVisitor).map(Self)
    }
}

struct HookJsonVisitor;

impl<'de> Visitor<'de> for HookJsonVisitor {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("JSON without duplicate object keys")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut fields: A) -> Result<Value, A::Error> {
        let mut object = Map::new();
        while let Some(key) = fields.next_key::<String>()? {
            if object.contains_key(&key) {
                return Err(de::Error::custom(format!("duplicate JSON key '{key}'")));
            }
            let HookJson(value) = fields.next_value()?;
            object.insert(key, value);
        }
        Ok(Value::Object(object))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut elements: A) -> Result<Value, A::Error> {
        let mut values = Vec::new();
        while let Some(HookJson(value)) = elements.next_element()? {
            values.push(value);
        }
        Ok(Value::Array(values))
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<Value, E> {
        Ok(Value::from(value))
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Value, E> {
        Ok(Value::from(value))
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Value, E> {
        Ok(Value::from(value))
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Value, E> {
        Ok(Value::from(value))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Value, E> {
        Ok(Value::from(value))
    }

    fn visit_unit<E: de::Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
}

fn metadata(path: &Path) -> io::Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn read_hooks(path: &Path) -> io::Result<Option<(Vec<u8>, Permissions)>> {
    let Some(meta) = metadata(path)? else {
        return Ok(None);
    };
    if !meta.is_file() {
        return Err(io::Error::other("hook file must be a regular file"));
    }
    Ok(Some((fs::read(path)?, meta.permissions())))
}

fn replace(
    path: &Path,
    dir: &Path,
    updated: &[u8],
    existing: Option<&(Vec<u8>, Permissions)>,
) -> io::Result<()> {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let temp = dir.join(format!(
        ".agentdash-hooks.{}.{timestamp}.tmp",
        std::process::id()
    ));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temp)?;
    let result = (|| {
        file.write_all(updated)?;
        if let Some((_, permissions)) = existing {
            file.set_permissions(permissions.clone())?;
        }
        file.sync_all()?;
        drop(file);
        // Refuse to overwrite a config edited while preparing the replacement.
        if read_hooks(path)?.as_ref() != existing {
            return Err(io::Error::other(
                "hook file changed during installation; retry",
            ));
        }
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn merge(config: &mut Value, remove: bool) -> Result<(), String> {
    let template: Value = serde_json::from_str(TEMPLATE).expect("valid Codex kit template");
    let template_hooks = template["hooks"]
        .as_object()
        .expect("Codex template hooks object");
    let root = config.as_object_mut().ok_or("expected a JSON object")?;
    if remove && !root.contains_key("hooks") {
        return Ok(());
    }
    let hooks = root
        .entry("hooks")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or("expected an object at hooks")?;
    for (event, default_groups) in template_hooks {
        let Some(groups) = hooks.get_mut(event) else {
            if !remove {
                hooks.insert(event.clone(), default_groups.clone());
            }
            continue;
        };
        let groups = groups
            .as_array_mut()
            .ok_or_else(|| format!("expected an array at hooks.{event}"))?;
        let current = default_groups[0]["hooks"][0]["command"]
            .as_str()
            .expect("Codex template hook command");
        merge_event(groups, event, default_groups, current, remove)?;
    }
    Ok(())
}

fn merge_event(
    groups: &mut Vec<Value>,
    event: &str,
    default_groups: &Value,
    current: &str,
    remove: bool,
) -> Result<(), String> {
    let old = current
        .strip_suffix(" || true")
        .expect("Codex hook fallthrough");
    let mut registered = false;
    let mut default_registered = false;
    let mut emptied = Vec::new();
    for (index, group) in groups.iter_mut().enumerate() {
        let group = group
            .as_object_mut()
            .ok_or_else(|| format!("expected an object at hooks.{event}[{index}]"))?;
        let plain_group = group.len() == 1;
        let unfiltered = match group.get("matcher") {
            None | Some(Value::Null) => true,
            Some(matcher) => matches!(matcher.as_str(), Some("" | "*")),
        };
        let handlers = group
            .get_mut("hooks")
            .and_then(Value::as_array_mut)
            .ok_or_else(|| format!("expected an array at hooks.{event}[{index}].hooks"))?;
        let had_handlers = !handlers.is_empty();
        handlers.retain_mut(|handler| {
            let Some(command) = handler.get("command").and_then(Value::as_str) else {
                return true;
            };
            if handler["type"] != "command" || (command != current && command != old) {
                return true;
            }
            registered = true;
            // Explicit handler options identify a customized registration.
            if handler.as_object().is_some_and(|object| object.len() != 2) {
                return true;
            }
            if remove || (unfiltered && std::mem::replace(&mut default_registered, true)) {
                return false;
            }
            if command == old {
                handler["command"] = json!(current);
            }
            true
        });
        if plain_group && had_handlers && handlers.is_empty() {
            emptied.push(index);
        }
    }
    for index in emptied.into_iter().rev() {
        groups.remove(index);
    }
    if !remove && !registered {
        groups.push(default_groups[0].clone());
    }
    Ok(())
}
