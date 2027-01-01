//! Reads the OpenAPI documents of the contract.

use std::{fs, path::Path};

use serde_json::{Map, Value};
use yaml_rust2::{Yaml, YamlLoader};

pub struct Document(pub Value);

impl Document {
    /// `http` or `admin`.
    pub fn read(name: &str) -> Self {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("openapi")
            .join(format!("{name}.yaml"));
        let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{name}: {e}"));
        let documents = YamlLoader::load_from_str(&text).unwrap_or_else(|e| panic!("{name}: {e}"));
        let [document] = documents.as_slice() else {
            panic!("{name}: one document");
        };
        Self(json(document))
    }

    /// Follows the `$ref` of a node, which stay in the document.
    pub fn resolve<'a>(&'a self, mut node: &'a Value) -> &'a Value {
        while let Some(target) = node.get("$ref").and_then(Value::as_str) {
            let pointer = target.strip_prefix('#').expect("a reference to this file");
            let found = self.0.pointer(pointer);
            node = found.unwrap_or_else(|| panic!("nothing at {target}"));
        }
        node
    }

    pub fn object(&self, pointer: &str) -> &Map<String, Value> {
        let node = self.0.pointer(pointer);
        (node.and_then(Value::as_object)).unwrap_or_else(|| panic!("no object at {pointer}"))
    }

    /// The operations: the path, the method in lower case, and what they are.
    pub fn operations(&self) -> impl Iterator<Item = (&str, &str, &Value)> {
        self.object("/paths").iter().flat_map(|(path, item)| {
            let methods = item.as_object().expect("a path");
            (methods.iter())
                .filter(|(method, _)| !matches!(method.as_str(), "parameters" | "servers"))
                .map(|(method, operation)| (path.as_str(), method.as_str(), operation))
        })
    }
}

/// The strings of a list.
pub fn strings(node: &Value) -> Vec<&str> {
    let items = node.as_array().unwrap_or_else(|| panic!("no list: {node}"));
    (items.iter())
        .map(|item| item.as_str().unwrap_or_else(|| panic!("no string: {item}")))
        .collect()
}

fn json(yaml: &Yaml) -> Value {
    match yaml {
        Yaml::Null => Value::Null,
        Yaml::Boolean(boolean) => (*boolean).into(),
        Yaml::Integer(integer) => (*integer).into(),
        Yaml::String(string) => string.as_str().into(),
        Yaml::Array(items) => items.iter().map(json).collect(),
        Yaml::Hash(fields) => (fields.iter())
            .map(|(name, field)| {
                // A status can be written without quotes.
                let name = match name {
                    Yaml::String(name) => name.clone(),
                    Yaml::Integer(name) => name.to_string(),
                    other => panic!("a field named {other:?}"),
                };
                (name, json(field))
            })
            .collect(),
        other => panic!("no JSON for {other:?}"),
    }
}
