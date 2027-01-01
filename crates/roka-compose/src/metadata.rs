use crate::{Result, Value};
use serde::Deserialize;
use std::collections::BTreeMap;

/// A borrowed view of a Compose document. Decoding never resolves variables,
/// opens files, validates engine support or starts a process. The caller picks
/// the schema, and can borrow strings directly from the document.
///
/// ```
/// use roka_compose::ComposeFile;
/// use serde::Deserialize;
///
/// #[derive(Deserialize)]
/// struct Route<'a> { host: &'a str }
///
/// let file = ComposeFile::parse("
/// services:
///   web: {image: app, x-router: {host: shop.test}}
///   cache: {image: redis}
/// ")?;
/// let routes = file.metadata().service_extensions::<Route>("x-router")?;
/// assert_eq!(routes["web"].host, "shop.test");
/// assert!(!routes.contains_key("cache"));
/// # Ok::<(), roka_compose::Error>(())
/// ```
#[derive(Clone, Copy)]
pub struct Metadata<'a> {
    value: &'a Value,
}

impl<'a> Metadata<'a> {
    /// Inspect an existing model, such as an application-provided JSON document.
    pub fn new(value: &'a Value) -> Self {
        Self { value }
    }

    /// Decode the entire document. Serde's `flatten` can retain unknown fields.
    pub fn deserialize<T: Deserialize<'a>>(self) -> Result<T> {
        decode(self.value, "")
    }

    /// Decode an arbitrary field by JSON Pointer, e.g. `/volumes/data/x-backup`.
    /// A missing field returns `None`. A present null is passed to the decoder.
    pub fn at<T: Deserialize<'a>>(self, pointer: &str) -> Result<Option<T>> {
        if !pointer.is_empty() && !pointer.starts_with('/') {
            return Err("expected a JSON Pointer starting with '/'".into());
        }
        self.value
            .pointer(pointer)
            .map(|value| decode(value, pointer))
            .transpose()
    }

    /// Decode one service, including its extensions, into a caller-defined type.
    pub fn service<T: Deserialize<'a>>(self, name: &str) -> Result<Option<T>> {
        self.services()?
            .get(name)
            .map(|value| decode(value, &format!("services.{name}")))
            .transpose()
    }

    /// Collect only services that declare this extension, keyed by service name.
    /// Use `Option<T>` for a schema that permits an explicit null marker.
    /// A malformed entry fails the entire operation and identifies the field.
    pub fn service_extensions<T: Deserialize<'a>>(self, key: &str) -> Result<BTreeMap<String, T>> {
        if !key.starts_with("x-") || key.len() == 2 {
            return Err("expected an extension name starting with 'x-'".into());
        }
        let mut entries = BTreeMap::new();
        for (name, service) in self.services()? {
            let fields = service
                .as_object()
                .ok_or_else(|| format!("expected a mapping at services.{name}"))?;
            if let Some(value) = fields.get(key) {
                entries.insert(
                    name.clone(),
                    decode(value, &format!("services.{name}.{key}"))?,
                );
            }
        }
        Ok(entries)
    }

    fn services(self) -> Result<&'a serde_json::Map<String, Value>> {
        self.value["services"]
            .as_object()
            .ok_or_else(|| "expected a Compose services mapping".into())
    }
}

fn decode<'a, T: Deserialize<'a>>(value: &'a Value, prefix: &str) -> Result<T> {
    serde_path_to_error::deserialize(value).map_err(|error| {
        // Serde's underlying error may contain secret values or arbitrary text
        // from a custom deserializer. Only report the location.
        let path = error.path().to_string();
        let location = match (prefix, path.as_str()) {
            ("", ".") => "document root".into(),
            ("", _) => path,
            (_, ".") => prefix.into(),
            (_, field) if field.starts_with('[') => format!("{prefix}{field}"),
            _ => format!("{prefix}.{path}"),
        };
        format!("invalid Compose metadata at {location}").into()
    })
}
