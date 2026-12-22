//! Writing settings into an existing config.toml without losing what is there: comments, keys
//! this build does not know (a newer build's, say) and the file's own layout.

use toml_edit::{ArrayOfTables, Document, Item, Table, TableLike, Value};

use super::config::Config;

/// What this build knows about one key. Only known keys are ever changed or removed.
enum Shape {
    Value,
    Table(Fields),
    /// A table whose keys the user names; each entry has this shape.
    Map(&'static Shape),
    /// A list of tables, told apart by their `id`.
    Entries(Fields),
}

type Fields = &'static [(&'static str, Shape)];

const PROFILE: Fields = &[
    ("role", Shape::Value),
    ("model", Shape::Value),
    ("prompt", Shape::Value),
    ("agent", Shape::Value),
];

const ORCHESTRATOR: Fields = &[
    ("enabled", Shape::Value),
    ("orchestratorModel", Shape::Value),
    ("defaultWorkerModel", Shape::Value),
    ("maxConcurrent", Shape::Value),
    ("workerModels", Shape::Map(&Shape::Value)),
    ("workerProfiles", Shape::Map(&Shape::Table(PROFILE))),
    ("workerModelChosen", Shape::Value),
    ("workerHintShown", Shape::Value),
];

const TRUSTED_KEY: Fields = &[
    ("id", Shape::Value),
    ("public_key", Shape::Value),
    ("comment", Shape::Value),
];

const PLUGINS: Fields = &[
    ("registry", Shape::Value),
    ("signatures", Shape::Value),
    ("trusted_keys", Shape::Entries(TRUSTED_KEY)),
];

/// Every field of [`Config`], in the order it is written.
const CONFIG: Fields = &[
    ("provider", Shape::Value),
    ("base_url", Shape::Value),
    ("model", Shape::Value),
    ("effort", Shape::Value),
    ("mouse", Shape::Value),
    ("orchestrator", Shape::Table(ORCHESTRATOR)),
    ("plugins", Shape::Table(PLUGINS)),
];

/// `old` (the file as it is) with the settings of `cfg`, whose plain serialisation is `plain`.
/// An error leaves the caller with nothing to write.
pub(super) fn merge(old: &str, plain: &str, cfg: &Config) -> anyhow::Result<String> {
    let mut doc: Document = old.parse().map_err(|_| {
        anyhow::anyhow!("the existing file is not valid TOML, so it was left as it is")
    })?;
    let new: Document = plain.parse()?;
    // Comments of removed keys that have no later key to move to.
    let mut orphans = String::new();
    merge_fields(
        doc.as_table_mut(),
        Some(new.as_table()),
        CONFIG,
        &mut orphans,
    );
    if !orphans.is_empty() {
        let trailing = format!("{}{orphans}", doc.trailing().as_str().unwrap_or_default());
        doc.set_trailing(trailing);
    }
    let out = doc.to_string();
    // Never write a file that would not read back as what was asked for.
    let back = toml::from_str::<Config>(&out).ok().map(comparable);
    if back != Some(comparable(cfg.clone())) {
        anyhow::bail!("the settings could not be merged into the existing file; it was left as it is (edit it by hand)");
    }
    Ok(out)
}

/// An absent table and one with nothing set in it say the same (a table that only holds keys
/// this build does not know stays in the file, and one written only as its entries disappears
/// with the last of them).
fn comparable(mut c: Config) -> Config {
    c.orchestrator = c.orchestrator.filter(|o| *o != Default::default());
    c.plugins = c.plugins.filter(|p| *p != Default::default());
    c
}

fn merge_fields(
    old: &mut dyn TableLike,
    new: Option<&dyn TableLike>,
    fields: &[(&'static str, Shape)],
    orphans: &mut String,
) {
    for (key, shape) in fields {
        merge_key(old, new.and_then(|t| t.get(key)), key, shape, orphans);
    }
}

fn merge_key(
    old: &mut dyn TableLike,
    new: Option<&Item>,
    key: &str,
    shape: &Shape,
    orphans: &mut String,
) {
    let Some(item) = old.get_mut(key) else {
        if let Some(new) = new {
            old.insert(key, fresh(new));
        }
        return;
    };
    match new {
        Some(new) => merge_item(item, new, shape, orphans),
        None => {
            let gone = match shape {
                // A spelled-out default says the same as no key: it stays.
                Shape::Value => !is_default(item),
                Shape::Table(fields) => emptied(item, |t| merge_fields(t, None, fields, orphans)),
                Shape::Map(of) => emptied(item, |t| merge_map(t, None, of, orphans)),
                Shape::Entries(fields) => {
                    let had = entry_count(item);
                    merge_entries(item, None, fields, orphans);
                    had > 0 && entry_count(item) == 0
                }
            };
            if gone {
                remove_key(old, key, orphans);
            }
        }
    }
}

/// Run `strip` on a table; true when that took its last key.
fn emptied(item: &mut Item, strip: impl FnOnce(&mut dyn TableLike)) -> bool {
    let Some(table) = item.as_table_like_mut() else {
        return false;
    };
    let had = !table.is_empty();
    strip(&mut *table);
    had && table.is_empty()
}

fn merge_item(old: &mut Item, new: &Item, shape: &Shape, orphans: &mut String) {
    match shape {
        Shape::Value => {
            if !same(old, new) {
                let mut new = new.clone();
                // The spacing and the inline comment stay with the line.
                if let (Some(was), Some(is)) = (old.as_value(), new.as_value_mut()) {
                    *is.decor_mut() = was.decor().clone();
                }
                *old = new;
            }
        }
        Shape::Table(fields) => match (old.as_table_like_mut(), new.as_table_like()) {
            (Some(old), Some(new)) => merge_fields(old, Some(new), fields, orphans),
            _ => *old = fresh(new),
        },
        Shape::Map(of) => match (old.as_table_like_mut(), new.as_table_like()) {
            (Some(old), Some(new)) => merge_map(old, Some(new), of, orphans),
            _ => *old = fresh(new),
        },
        Shape::Entries(fields) => merge_entries(old, Some(new), fields, orphans),
    }
}

/// The user names the keys of a map: an entry that is no longer there is removed as a whole.
fn merge_map(
    old: &mut dyn TableLike,
    new: Option<&dyn TableLike>,
    of: &Shape,
    orphans: &mut String,
) {
    let mut keys: Vec<String> = old.iter().map(|(k, _)| k.to_string()).collect();
    for (k, _) in new.iter().flat_map(|t| t.iter()) {
        if !keys.iter().any(|have| have == k) {
            keys.push(k.to_string());
        }
    }
    for key in keys {
        match new.and_then(|t| t.get(&key)) {
            Some(item) => merge_key(old, Some(item), &key, of, orphans),
            None => remove_key(old, &key, orphans),
        }
    }
}

/// Keep the entries that are still wanted (with their comments and unknown keys), drop the
/// others, add the new ones.
fn merge_entries(
    old: &mut Item,
    new: Option<&Item>,
    fields: &[(&'static str, Shape)],
    orphans: &mut String,
) {
    let mut wanted: Vec<Table> = match new {
        Some(Item::ArrayOfTables(a)) => a.iter().cloned().collect(),
        Some(Item::Value(Value::Array(a))) => a
            .iter()
            .filter_map(|v| v.as_inline_table().cloned())
            .map(|t| t.into_table())
            .collect(),
        _ => Vec::new(),
    };
    match old {
        Item::ArrayOfTables(list) => {
            let mut i = 0;
            while let Some(entry) = list.get_mut(i) {
                match claim(entry, &mut wanted) {
                    Some(new) => {
                        merge_fields(entry, Some(&new), fields, orphans);
                        i += 1;
                    }
                    None => list.remove(i),
                }
            }
            for new in wanted {
                if let Item::Table(t) = fresh(&Item::Table(new)) {
                    list.push(t);
                }
            }
        }
        Item::Value(Value::Array(list)) => {
            let mut i = 0;
            while i < list.len() {
                let kept = list
                    .get_mut(i)
                    .and_then(Value::as_inline_table_mut)
                    .and_then(|entry| {
                        let new = claim(entry, &mut wanted)?;
                        merge_fields(entry, Some(&new), fields, orphans);
                        Some(())
                    });
                if kept.is_some() {
                    i += 1;
                } else {
                    list.remove(i);
                }
            }
            for new in wanted {
                list.push_formatted(Value::InlineTable(new.into_inline_table()));
            }
        }
        _ => {
            if let Some(new) = new {
                *old = fresh(new);
            }
        }
    }
}

/// Take the wanted entry that stands for `old`: same id and key, else same id.
fn claim(old: &dyn TableLike, wanted: &mut Vec<Table>) -> Option<Table> {
    fn text(item: Option<&Item>) -> Option<&str> {
        item.and_then(Item::as_str)
    }
    let id = text(old.get("id"));
    let key = text(old.get("public_key"));
    let i = wanted
        .iter()
        .position(|t| text(t.get("id")) == id && text(t.get("public_key")) == key)
        .or_else(|| wanted.iter().position(|t| text(t.get("id")) == id))?;
    Some(wanted.remove(i))
}

fn entry_count(item: &Item) -> usize {
    match item {
        Item::ArrayOfTables(a) => a.len(),
        Item::Value(Value::Array(a)) => a.len(),
        _ => 0,
    }
}

fn is_default(item: &Item) -> bool {
    item.as_bool() == Some(false) || item.as_array().is_some_and(|a| a.is_empty())
}

fn same(a: &Item, b: &Item) -> bool {
    match (a.as_value(), b.as_value()) {
        (Some(Value::String(a)), Some(Value::String(b))) => a.value() == b.value(),
        (Some(Value::Integer(a)), Some(Value::Integer(b))) => a.value() == b.value(),
        (Some(Value::Boolean(a)), Some(Value::Boolean(b))) => a.value() == b.value(),
        _ => false,
    }
}

/// Remove a key, moving the comment lines above it to the next key so they are not lost.
fn remove_key(table: &mut dyn TableLike, key: &str, orphans: &mut String) {
    let above_key = table
        .key_decor(key)
        .and_then(|d| d.prefix())
        .and_then(|p| p.as_str());
    let above_header = table
        .get(key)
        .and_then(Item::as_table)
        .and_then(|t| t.decor().prefix())
        .and_then(|p| p.as_str());
    let comment: String = [above_key, above_header]
        .into_iter()
        .flatten()
        .filter(|p| p.contains('#'))
        .collect();
    let next = table
        .iter()
        .skip_while(|(k, _)| *k != key)
        .skip(1)
        .find(|(_, v)| v.is_value())
        .map(|(k, _)| k.to_string());
    table.remove(key);
    if comment.is_empty() {
        return;
    }
    if let Some(next) = next {
        if let Some(decor) = table.key_decor_mut(&next) {
            let own = decor.prefix().and_then(|p| p.as_str()).unwrap_or_default();
            let joined = format!("{comment}{own}");
            decor.set_prefix(joined);
            return;
        }
    }
    orphans.push_str(&comment);
}

/// A copy of a new item without the positions and spacing of the document it came from.
fn fresh(item: &Item) -> Item {
    match item {
        Item::Table(t) => {
            let mut out = Table::new();
            for (k, v) in t.iter() {
                out.insert(k, fresh(v));
            }
            // No empty `[header]` above a table that only holds tables.
            let only_tables = !out.is_empty() && out.iter().all(|(_, v)| v.is_table());
            out.set_implicit(only_tables);
            Item::Table(out)
        }
        Item::ArrayOfTables(a) => {
            let mut out = ArrayOfTables::new();
            for t in a.iter() {
                if let Item::Table(t) = fresh(&Item::Table(t.clone())) {
                    out.push(t);
                }
            }
            Item::ArrayOfTables(out)
        }
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::super::config::{
        load_from, save_to, OrchestratorSettings, PluginSettings, TrustedKeyEntry,
    };
    use super::*;

    fn file(body: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, body).unwrap();
        (dir, path)
    }

    const HAND_EDITED: &str = r#"# my settings
provider = "openai"
# base_url = "https://other.example/v1"
# model = "other-model"
base_url = "https://gw.example/v1" # the gateway
model = "gpt-4.1" # daily driver
future_key = 7

[orchestrator]
# workers stay on
enabled = true
futureSetting = "x"

[orchestrator.workerProfiles.tester]
role = "review" # careful one
future = 1

# trust notes
[plugins]
registry = "/r/index.json"

[[plugins.trusted_keys]]
# the team key
id = "team"
public_key = "RWQteam"
expires = "2030"

[newer_table]
a = 1
"#;

    #[test]
    fn saving_what_was_loaded_leaves_the_file_byte_for_byte() {
        let (_d, p) = file(HAND_EDITED);
        let cfg = load_from(&p).unwrap().unwrap();
        save_to(&p, &cfg).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), HAND_EDITED);
    }

    #[test]
    fn a_change_keeps_comments_and_unknown_keys() {
        let (_d, p) = file(HAND_EDITED);
        let mut cfg = load_from(&p).unwrap().unwrap();
        cfg.model = Some("gpt-5".into());
        cfg.effort = Some("high".into());
        cfg.orchestrator.as_mut().unwrap().max_concurrent = Some(2);
        cfg.plugins
            .as_mut()
            .unwrap()
            .trusted_keys
            .push(TrustedKeyEntry {
                id: "second".into(),
                public_key: "RWQsecond".into(),
                comment: None,
            });
        save_to(&p, &cfg).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        for kept in [
            "# my settings",
            "# base_url = \"https://other.example/v1\"",
            "model = \"gpt-5\" # daily driver",
            "future_key = 7",
            "# workers stay on",
            "futureSetting = \"x\"",
            "role = \"review\" # careful one",
            "future = 1",
            "# trust notes",
            "# the team key",
            "expires = \"2030\"",
            "[newer_table]",
        ] {
            assert!(text.contains(kept), "{kept}: {text}");
        }
        assert_eq!(load_from(&p).unwrap().unwrap(), cfg);
    }

    #[test]
    fn removed_settings_leave_their_comments_and_unknown_keys_behind() {
        let (_d, p) = file(HAND_EDITED);
        // What logout writes, without the tables.
        let cfg = Config::default();
        save_to(&p, &cfg).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        for gone in ["gpt-4.1", "gw.example/v1\" #", "RWQteam", "/r/index.json"] {
            assert!(!text.contains(gone), "{gone}: {text}");
        }
        for kept in [
            "# my settings",
            "# model = \"other-model\"",
            "future_key = 7",
            "futureSetting = \"x\"",
            "[newer_table]",
        ] {
            assert!(text.contains(kept), "{kept}: {text}");
        }
        let back = load_from(&p).unwrap().unwrap();
        assert_eq!(back.provider, None);
        assert_eq!(back.model, None);
    }

    #[test]
    fn tables_and_entries_can_be_added_and_removed() {
        let (_d, p) = file("# only a note\nprovider = \"openai\"\n");
        let mut cfg = load_from(&p).unwrap().unwrap();
        cfg.orchestrator = Some(OrchestratorSettings {
            enabled: true,
            worker_models: [("explore".to_string(), "e".to_string())].into(),
            ..Default::default()
        });
        cfg.plugins = Some(PluginSettings {
            trusted_keys: vec![TrustedKeyEntry {
                id: "k".into(),
                public_key: "RWQk".into(),
                comment: Some("c".into()),
            }],
            ..Default::default()
        });
        save_to(&p, &cfg).unwrap();
        assert_eq!(load_from(&p).unwrap().unwrap(), cfg);
        cfg.orchestrator.as_mut().unwrap().worker_models.clear();
        cfg.plugins.as_mut().unwrap().trusted_keys.clear();
        save_to(&p, &cfg).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(
            !text.contains("explore") && !text.contains("RWQk"),
            "{text}"
        );
        assert!(text.contains("# only a note"), "{text}");
    }

    #[test]
    fn inline_tables_are_merged_in_place() {
        let (_d, p) = file(
            "plugins = { future = 1, trusted_keys = [{ id = \"a\", public_key = \"A\", x = 2 }, { id = \"b\", public_key = \"B\" }] }\n",
        );
        let mut cfg = load_from(&p).unwrap().unwrap();
        let keys = &mut cfg.plugins.as_mut().unwrap().trusted_keys;
        keys.remove(1);
        keys.push(TrustedKeyEntry {
            id: "c".into(),
            public_key: "C".into(),
            comment: None,
        });
        save_to(&p, &cfg).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(
            text.contains("future = 1") && text.contains("x = 2"),
            "{text}"
        );
        assert_eq!(load_from(&p).unwrap().unwrap(), cfg);
    }

    #[test]
    fn a_file_that_cannot_be_parsed_is_not_overwritten() {
        let broken = "provider = \"openai\"\n[orchestrator\n";
        let (_d, p) = file(broken);
        assert!(save_to(&p, &Config::default()).is_err());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), broken);
    }

    /// A field added to `Config` must be listed here too, or it could never be removed again.
    #[test]
    fn every_written_key_is_known() {
        fn check(table: &Table, fields: &[(&'static str, Shape)]) {
            for (k, v) in table.iter() {
                let shape = &fields.iter().find(|(name, _)| *name == k).expect(k).1;
                match (shape, v) {
                    (Shape::Table(f), Item::Table(t)) => check(t, f),
                    (Shape::Entries(f), Item::ArrayOfTables(a)) => {
                        a.iter().for_each(|t| check(t, f))
                    }
                    (Shape::Map(Shape::Table(f)), Item::Table(t)) => {
                        t.iter().for_each(|(_, e)| check(e.as_table().unwrap(), f))
                    }
                    _ => {}
                }
            }
        }
        let text = Some("x".to_string());
        let cfg = Config {
            provider: text.clone(),
            base_url: text.clone(),
            model: text.clone(),
            effort: text.clone(),
            mouse: true,
            orchestrator: Some(OrchestratorSettings {
                enabled: true,
                orchestrator_model: text.clone(),
                default_worker_model: text.clone(),
                max_concurrent: Some(1),
                worker_models: [("explore".to_string(), "e".to_string())].into(),
                worker_profiles: [(
                    "t".to_string(),
                    pipishrimp_protocol::WorkerProfile {
                        role: pipishrimp_protocol::AgentRole::Code,
                        model: text.clone(),
                        prompt: text.clone(),
                        agent: text.clone(),
                    },
                )]
                .into(),
                worker_model_chosen: true,
                worker_hint_shown: true,
            }),
            plugins: Some(PluginSettings {
                registry: text.clone(),
                signatures: text.clone(),
                trusted_keys: vec![TrustedKeyEntry {
                    id: "k".into(),
                    public_key: "p".into(),
                    comment: text,
                }],
            }),
        };
        let doc: Document = toml::to_string_pretty(&cfg).unwrap().parse().unwrap();
        check(doc.as_table(), CONFIG);
    }
}
