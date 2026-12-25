//! Applies builder transactions to the JSON returned by `build.loadData`.
//!
//! Follows `packages/project-build/src/state/patch.ts`: patches address
//! collections as maps, while the JSON stores them as arrays.

use std::collections::BTreeSet;

use anyhow::{Context, Result, anyhow, bail};
use indexmap::IndexMap;
use serde_json::{Map, Value};

type Collection = IndexMap<String, Value>;

fn item_key(namespace: &str, item: &Value) -> Result<String> {
    let field = |name: &str| {
        item.get(name)
            .and_then(Value::as_str)
            .with_context(|| format!("{namespace} item without {name}"))
    };
    Ok(match namespace {
        "styles" => format!(
            "{}:{}:{}:{}",
            field("styleSourceId")?,
            field("breakpointId")?,
            field("property")?,
            item.get("state").and_then(Value::as_str).unwrap_or("")
        ),
        "styleSourceSelections" => field("instanceId")?.to_owned(),
        _ => field("id")?.to_owned(),
    })
}

fn is_collection(namespace: &str) -> bool {
    matches!(
        namespace,
        "instances"
            | "props"
            | "styles"
            | "styleSources"
            | "styleSourceSelections"
            | "dataSources"
            | "resources"
            | "assets"
            | "assetFolders"
            | "breakpoints"
    )
}

fn is_page_collection(key: &str) -> bool {
    matches!(key, "pages" | "folders" | "pageTemplates")
}

fn to_collection(namespace: &str, value: Value) -> Result<Collection> {
    match value {
        Value::Array(items) => items
            .into_iter()
            .map(|item| Ok((item_key(namespace, &item)?, item)))
            .collect(),
        Value::Object(items) => Ok(items.into_iter().collect()),
        Value::Null => Ok(Collection::new()),
        _ => bail!("{namespace} is not a collection"),
    }
}

fn segment(value: &Value) -> Result<String> {
    match value {
        Value::String(text) => Ok(text.clone()),
        Value::Number(number) => Ok(number.to_string()),
        _ => bail!("invalid patch path"),
    }
}

struct Patch<'a> {
    op: &'a str,
    path: Vec<String>,
    // JSON drops `undefined`: a set without a value unsets the field.
    value: Option<&'a Value>,
}

impl<'a> Patch<'a> {
    fn parse(patch: &'a Value) -> Result<Self> {
        let op = patch["op"].as_str().context("patch without op")?;
        if !matches!(op, "add" | "replace" | "remove") {
            bail!("unknown patch operation {op}");
        }
        let path = patch["path"]
            .as_array()
            .context("patch without path")?
            .iter()
            .map(segment)
            .collect::<Result<_>>()?;
        Ok(Self {
            op,
            path,
            value: patch.get("value"),
        })
    }
}

fn apply_to_value(
    target: &mut Value,
    op: &str,
    path: &[String],
    value: Option<&Value>,
) -> Result<()> {
    let Some((key, parents)) = path.split_last() else {
        *target = value.cloned().unwrap_or(Value::Null);
        return Ok(());
    };
    let mut parent = target;
    for part in parents {
        parent = match parent {
            Value::Object(object) => object.get_mut(part),
            Value::Array(items) => part
                .parse::<usize>()
                .ok()
                .and_then(|index| items.get_mut(index)),
            _ => None,
        }
        .ok_or_else(|| anyhow!("missing patch path \"{part}\""))?;
    }
    match parent {
        Value::Object(object) => match (op, value) {
            ("remove", _) | (_, None) => {
                object.shift_remove(key);
            }
            (_, Some(value)) => {
                object.insert(key.clone(), value.clone());
            }
        },
        Value::Array(items) => {
            let value = value.cloned().unwrap_or(Value::Null);
            if key == "length" && op == "replace" {
                let length = value.as_u64().context("invalid array length")?;
                items.truncate(length as usize);
                return Ok(());
            }
            let index = if key == "-" {
                items.len()
            } else {
                key.parse::<usize>().context("invalid array index")?
            };
            match op {
                "add" => items.insert(index.min(items.len()), value),
                "replace" => {
                    *items
                        .get_mut(index)
                        .ok_or_else(|| anyhow!("missing patch path \"{key}\""))? = value
                }
                _ => {
                    if index < items.len() {
                        items.remove(index);
                    }
                }
            }
        }
        _ => bail!("cannot patch a plain value"),
    }
    Ok(())
}

fn apply_to_collection(
    namespace: &str,
    items: &mut Collection,
    op: &str,
    path: &[String],
    value: Option<&Value>,
) -> Result<()> {
    match path {
        [] => {
            *items = to_collection(namespace, value.cloned().unwrap_or(Value::Null))?;
        }
        [key] if op == "remove" => {
            items.shift_remove(key);
        }
        [key] => {
            if op == "replace" && !items.contains_key(key) {
                bail!("missing patch path \"{key}\"");
            }
            items.insert(key.clone(), value.cloned().unwrap_or(Value::Null));
        }
        [key, rest @ ..] => {
            let item = items
                .get_mut(key)
                .ok_or_else(|| anyhow!("missing patch path \"{key}\""))?;
            apply_to_value(item, op, rest, value)?;
        }
    }
    Ok(())
}

fn payload(transaction: &Value) -> impl Iterator<Item = (&str, &Vec<Value>)> {
    transaction["payload"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|change| Some((change["namespace"].as_str()?, change["patches"].as_array()?)))
}

/// Applies the transactions to a copy of `data`; an error leaves it untouched.
pub fn apply_transactions<'a>(
    data: &Value,
    transactions: impl IntoIterator<Item = &'a Value>,
) -> Result<Value> {
    let mut data = data.clone();
    let object = data
        .as_object_mut()
        .context("project data is not an object")?;
    // Converting an array to a map is linear: do it once for the whole batch.
    let mut collections: IndexMap<String, Collection> = IndexMap::new();
    let mut page_collections: IndexMap<String, Collection> = IndexMap::new();

    for transaction in transactions {
        for (namespace, patches) in payload(transaction) {
            for patch in patches {
                let Patch { op, path, value } = Patch::parse(patch)?;
                apply_one(
                    object,
                    &mut collections,
                    &mut page_collections,
                    namespace,
                    op,
                    &path,
                    value,
                )
                .with_context(|| format!("cannot apply a change to {namespace}"))?;
            }
        }
    }

    for (namespace, items) in collections {
        object.insert(namespace, items.into_values().collect());
    }
    if !page_collections.is_empty() {
        let pages = object
            .get_mut("pages")
            .and_then(Value::as_object_mut)
            .context("project without pages")?;
        for (key, items) in page_collections {
            pages.insert(key, items.into_values().collect());
        }
    }
    Ok(data)
}

fn apply_one(
    object: &mut Map<String, Value>,
    collections: &mut IndexMap<String, Collection>,
    page_collections: &mut IndexMap<String, Collection>,
    namespace: &str,
    op: &str,
    path: &[String],
    value: Option<&Value>,
) -> Result<()> {
    if is_collection(namespace) {
        if !collections.contains_key(namespace) {
            let items = object.get(namespace).cloned().unwrap_or(Value::Null);
            collections.insert(namespace.to_owned(), to_collection(namespace, items)?);
        }
        return apply_to_collection(namespace, &mut collections[namespace], op, path, value);
    }
    match namespace {
        "pages" => {
            if let [key, rest @ ..] = path
                && is_page_collection(key)
            {
                if !page_collections.contains_key(key) {
                    let items = object["pages"].get(key).cloned().unwrap_or(Value::Null);
                    page_collections.insert(key.clone(), to_collection(key, items)?);
                }
                return apply_to_collection(
                    key,
                    &mut page_collections[key.as_str()],
                    op,
                    rest,
                    value,
                );
            }
            if path.is_empty() {
                page_collections.clear();
            }
        }
        "projectSettings" | "marketplaceProduct" => {}
        _ => bail!("unknown namespace"),
    }
    let target = object
        .entry(namespace)
        .or_insert_with(|| Value::Object(Map::new()));
    apply_to_value(target, op, path, value)
}

/// `namespace/key` of every element the transactions touch.
fn touched<'a>(transactions: impl IntoIterator<Item = &'a Value>) -> BTreeSet<(String, String)> {
    let mut keys = BTreeSet::new();
    for transaction in transactions {
        for (namespace, patches) in payload(transaction) {
            for patch in patches.iter().filter_map(|patch| Patch::parse(patch).ok()) {
                let depth = match patch.path.first() {
                    Some(first) if namespace == "pages" && is_page_collection(first) => 2,
                    _ => 1,
                };
                let key = patch.path.iter().take(depth).cloned().collect::<Vec<_>>();
                keys.insert((namespace.to_owned(), key.join("/")));
            }
        }
    }
    keys
}

fn lookup(data: &Value, namespace: &str, key: &str) -> Option<Value> {
    let value = data.get(namespace)?;
    if key.is_empty() {
        return Some(value.clone());
    }
    let find = |namespace: &str, items: &Value, key: &str| {
        items
            .as_array()?
            .iter()
            .find(|item| item_key(namespace, item).is_ok_and(|found| found == key))
            .cloned()
    };
    if is_collection(namespace) {
        return find(namespace, value, key);
    }
    match key.split_once('/') {
        Some((collection, id)) if namespace == "pages" => {
            find(collection, value.get(collection)?, id)
        }
        _ => value.get(key).cloned(),
    }
}

/// Elements changed both here (by the transactions) and on the server since
/// `base`, as `(namespace, key)`.
pub fn overlap<'a>(
    base: &Value,
    server: &Value,
    transactions: impl IntoIterator<Item = &'a Value>,
) -> Vec<(String, String)> {
    touched(transactions)
        .into_iter()
        .filter(|(namespace, key)| lookup(base, namespace, key) != lookup(server, namespace, key))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn data() -> Value {
        json!({
            "version": 3,
            "pages": {
                "homePageId": "home",
                "pages": [{"id": "home", "name": "Home", "meta": {}}],
                "folders": [{"id": "root", "children": ["home"]}]
            },
            "projectSettings": {"meta": {}},
            "instances": [
                {"id": "body", "children": [{"type": "id", "value": "a"}]},
                {"id": "a", "children": []}
            ],
            "styles": [
                {"styleSourceId": "s", "breakpointId": "b", "property": "color", "value": 1}
            ],
            "styleSourceSelections": [{"instanceId": "a", "values": ["s"]}]
        })
    }

    fn transaction(namespace: &str, patches: Value) -> Value {
        json!({"id": "t", "payload": [{"namespace": namespace, "patches": patches}]})
    }

    fn apply(namespace: &str, patches: Value) -> Result<Value> {
        apply_transactions(&data(), [&transaction(namespace, patches)])
    }

    #[test]
    fn edits_collections_by_key_and_keeps_the_order() {
        let result = apply(
            "instances",
            json!([
                {"op": "add", "path": ["body", "children", 0], "value": {"type": "id", "value": "b"}},
                {"op": "add", "path": ["b"], "value": {"id": "b", "children": []}},
                {"op": "replace", "path": ["a"], "value": {"id": "a", "children": [], "label": "x"}}
            ]),
        )
        .unwrap();
        let ids: Vec<_> = result["instances"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| &i["id"])
            .collect();
        assert_eq!(ids, ["body", "a", "b"]);
        assert_eq!(result["instances"][0]["children"][0]["value"], "b");
        assert_eq!(result["instances"][0]["children"][1]["value"], "a");
        assert_eq!(result["instances"][1]["label"], "x");
    }

    #[test]
    fn keys_styles_like_the_builder() {
        let result = apply(
            "styles",
            json!([
                {"op": "replace", "path": ["s:b:color:", "value"], "value": 2},
                {"op": "add", "path": ["s:b:color::hover"], "value":
                    {"styleSourceId": "s", "breakpointId": "b", "property": "color", "state": ":hover", "value": 3}}
            ]),
        )
        .unwrap();
        assert_eq!(result["styles"][0]["value"], 2);
        assert_eq!(result["styles"][1]["state"], ":hover");
        let result = apply("styles", json!([{"op": "remove", "path": ["s:b:color:"]}])).unwrap();
        assert_eq!(result["styles"], json!([]));
    }

    #[test]
    fn edits_pages_and_their_nested_collections() {
        let result = apply(
            "pages",
            json!([
                {"op": "replace", "path": ["pages", "home", "name"], "value": "Start"},
                {"op": "add", "path": ["pages", "p2"], "value": {"id": "p2"}},
                {"op": "add", "path": ["folders", "root", "children", 1], "value": "p2"},
                {"op": "add", "path": ["pageTemplates", "t"], "value": {"id": "t"}},
                {"op": "replace", "path": ["homePageId"], "value": "p2"}
            ]),
        )
        .unwrap();
        let pages = &result["pages"];
        assert_eq!(pages["pages"][0]["name"], "Start");
        assert_eq!(pages["pages"][1]["id"], "p2");
        assert_eq!(pages["folders"][0]["children"], json!(["home", "p2"]));
        assert_eq!(pages["pageTemplates"], json!([{"id": "t"}]));
        assert_eq!(pages["homePageId"], "p2");
    }

    #[test]
    fn treats_a_missing_value_as_undefined() {
        let result = apply(
            "projectSettings",
            json!([
                {"op": "add", "path": ["meta", "code"], "value": "x"},
                {"op": "replace", "path": ["meta", "code"]}
            ]),
        )
        .unwrap();
        assert_eq!(result["projectSettings"], json!({"meta": {}}));
        let result = apply(
            "marketplaceProduct",
            json!([{"op": "replace", "path": [], "value": {"name": "n"}}]),
        )
        .unwrap();
        assert_eq!(result["marketplaceProduct"]["name"], "n");
    }

    #[test]
    fn refuses_changes_to_missing_elements() {
        assert!(
            apply(
                "instances",
                json!([{"op": "replace", "path": ["gone"], "value": {}}])
            )
            .is_err()
        );
        assert!(
            apply(
                "instances",
                json!([{"op": "add", "path": ["gone", "label"], "value": "x"}])
            )
            .is_err()
        );
        assert!(apply("unknown", json!([{"op": "add", "path": ["a"], "value": 1}])).is_err());
    }

    #[test]
    fn overlap_lists_what_changed_on_both_sides() {
        let mine = transaction(
            "instances",
            json!([{"op": "add", "path": ["a", "label"], "value": "mine"}]),
        );
        let mut server = data();
        server["instances"][0]["label"] = json!("theirs");
        server["pages"]["pages"][0]["name"] = json!("theirs");
        assert!(overlap(&data(), &server, [&mine]).is_empty());

        server["instances"][1]["label"] = json!("theirs");
        assert_eq!(
            overlap(&data(), &server, [&mine]),
            [("instances".into(), "a".into())]
        );

        let page = transaction(
            "pages",
            json!([{"op": "replace", "path": ["pages", "home", "title"], "value": "x"}]),
        );
        assert_eq!(
            overlap(&data(), &server, [&page]),
            [("pages".into(), "pages/home".into())]
        );
    }
}
