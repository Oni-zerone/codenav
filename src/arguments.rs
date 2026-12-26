//! The names a caller gives to a tool's arguments: the target under another tool's name for
//! it, and the names a tool does not know.

use std::borrow::Cow;

use anyhow::{Result, bail};
use serde_json::Value;

/// Names of the argument that says what a tool with a single target is about: each tool
/// documents one and takes the others for it.
const TARGET_NAMES: [&str; 5] = ["id", "path", "file", "symbol", "name"];

/// Arguments read for every tool, whether or not its schema offers them.
const COMMON: [&str; 3] = ["project", "format", "token_budget"];

/// A required argument that was not given.
#[derive(Debug)]
pub(crate) struct Missing(String);

impl Missing {
    pub(crate) fn required(key: &str) -> Missing {
        Missing(format!("missing required argument `{key}`"))
    }

    pub(crate) fn other(message: &str) -> Missing {
        Missing(message.to_string())
    }
}

impl std::fmt::Display for Missing {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Missing {}

/// The argument naming the target of a tool that has only one. In the other tools these
/// names mean something else (`path` is a filter, `name` the member of `find_usages`).
fn documented_target(tool: &str) -> Option<&'static str> {
    Some(match tool {
        "get_symbol" | "get_neighbors" | "get_community" | "impact_analysis" | "tests_for" => "id",
        "file_outline" => "path",
        "read_code" => "file",
        _ => return None,
    })
}

/// The arguments with the target under its documented name, also when it was given under
/// another one of `TARGET_NAMES`; and a note when one of those is ignored, because the
/// documented argument is there with another value.
pub(crate) fn with_target<'a>(
    tool: &str,
    args: &'a Value,
) -> Result<(Cow<'a, Value>, Option<String>)> {
    let Some(documented) = documented_target(tool) else {
        return Ok((Cow::Borrowed(args), None));
    };
    let targets: Vec<(&str, &Value)> = TARGET_NAMES
        .into_iter()
        .filter_map(|name| Some((name, given(args, name)?)))
        .collect();
    // A community may be given by number instead, which comes first.
    let by_number = (tool == "get_community").then_some("community");
    let used = by_number
        .into_iter()
        .chain([documented])
        .find_map(|name| Some((name, given(args, name)?)));
    if let Some((name, value)) = used {
        let ignored: Vec<&str> = targets
            .iter()
            .filter(|(_, v)| *v != value)
            .map(|(other, _)| *other)
            .collect();
        let note = (!ignored.is_empty())
            .then(|| format!("{} ignored: `{name}` is given", quoted(&ignored)));
        return Ok((Cow::Borrowed(args), note));
    }
    let Some(&(alias, value)) = targets.first() else {
        return Ok((Cow::Borrowed(args), None));
    };
    if let Some((other, second)) = targets.iter().find(|(_, v)| *v != value) {
        bail!(
            "`{alias}` ({value}) and `{other}` ({second}) both stand for `{documented}` here: \
             pass only `{documented}`"
        );
    }
    if !value.is_string() {
        bail!("argument `{alias}` must be a string, got {value}");
    }
    let mut args = args.clone();
    args[documented] = value.clone();
    Ok((Cow::Owned(args), None))
}

/// The arguments given that `tool` does not know: neither in the properties of its schema
/// nor another name of its target, nor common to every tool.
pub(crate) fn unknown<'a>(tool: &str, args: &'a Value, properties: &Value) -> Vec<&'a str> {
    let has_target = documented_target(tool).is_some();
    args.as_object()
        .into_iter()
        .flatten()
        .filter(|(_, value)| !value.is_null())
        .map(|(name, _)| name.as_str())
        .filter(|name| properties.get(name).is_none() && !COMMON.contains(name))
        .filter(|name| !(has_target && TARGET_NAMES.contains(name)))
        .collect()
}

/// Argument names as a message shows them: `` `a`, `b` ``.
pub(crate) fn quoted(names: &[&str]) -> String {
    let names: Vec<String> = names.iter().map(|n| format!("`{n}`")).collect();
    names.join(", ")
}

/// An argument's value; null is as good as none.
fn given<'a>(args: &'a Value, name: &str) -> Option<&'a Value> {
    args.get(name).filter(|v| !v.is_null())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_target_under_another_name_is_the_documented_argument() {
        for (tool, documented) in [
            ("get_symbol", "id"),
            ("get_neighbors", "id"),
            ("get_community", "id"),
            ("impact_analysis", "id"),
            ("tests_for", "id"),
            ("file_outline", "path"),
            ("read_code", "file"),
        ] {
            for alias in TARGET_NAMES {
                let args = json!({ alias: "a.ts", documented: "a.ts" });
                let mut given = args.clone();
                if alias != documented {
                    given[documented] = Value::Null;
                }
                let (args_read, note) = with_target(tool, &given).unwrap();
                assert_eq!((&*args_read, note), (&args, None), "{tool} {alias}");
            }
        }
    }

    #[test]
    fn other_tools_keep_their_arguments() {
        let args = json!({ "path": "src", "name": "x", "file": "y" });
        for tool in ["search_symbols", "find_usages", "diff_impact", "find_paths"] {
            assert_eq!(*with_target(tool, &args).unwrap().0, args, "{tool}");
        }
    }

    #[test]
    fn the_documented_argument_wins_with_a_note_when_another_differs() {
        let note = |tool: &str, args: Value| {
            let (read, note) = with_target(tool, &args).unwrap();
            assert_eq!(*read, args);
            note
        };
        assert_eq!(
            note(
                "get_symbol",
                json!({ "id": "f", "path": "a.ts", "name": "f", "file": 1 })
            ),
            Some("`path`, `file` ignored: `id` is given".to_string())
        );
        assert_eq!(
            note("get_community", json!({ "community": 0, "path": "a.ts" })),
            Some("`path` ignored: `community` is given".to_string())
        );
        assert_eq!(note("get_community", json!({ "community": 0 })), None);
        assert_eq!(
            note(
                "get_community",
                json!({ "community": 0, "id": "zzz", "path": "y" })
            ),
            Some("`id`, `path` ignored: `community` is given".to_string())
        );
    }

    #[test]
    fn different_targets_without_the_documented_one_are_refused() {
        let error = |args: Value| with_target("get_symbol", &args).unwrap_err().to_string();
        assert_eq!(
            error(json!({ "path": "a.ts", "symbol": "f" })),
            "`path` (\"a.ts\") and `symbol` (\"f\") both stand for `id` here: pass only `id`"
        );
        assert_eq!(
            error(json!({ "path": 3 })),
            "argument `path` must be a string, got 3"
        );
        let same = json!({ "path": "a.ts", "file": "a.ts" });
        assert_eq!(with_target("get_symbol", &same).unwrap().0["id"], "a.ts");
    }

    #[test]
    fn unknown_arguments_are_neither_in_the_schema_nor_names_of_the_target() {
        let properties = json!({ "id": {}, "depth": {} });
        let args = json!({ "path": "a.ts", "depth": 1, "target": "x", "dept": 2, "off": null });
        assert_eq!(
            unknown("get_symbol", &args, &properties),
            ["target", "dept"]
        );
        assert_eq!(
            unknown("find_paths", &args, &properties),
            ["path", "target", "dept"]
        );
        let common = json!({ "format": "text", "token_budget": 300, "project": "a" });
        assert!(unknown("explore", &common, &properties).is_empty());
        assert!(unknown("get_symbol", &Value::Null, &properties).is_empty());
    }
}
