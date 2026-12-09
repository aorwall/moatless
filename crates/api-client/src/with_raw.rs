//! A decoded response that keeps the body the server sent.

use std::ops::Deref;

use serde::de::{DeserializeOwned, Error as _};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A response decoded as `T`, carrying the server's JSON beside it.
///
/// Serializes as that JSON, not as `T`, so fields newer than this client's
/// schemas survive a `--json` print. There is deliberately no `DerefMut`: a
/// mutated `T` would print the stale body, so a caller that edits a response
/// takes it apart with [`WithRaw::into_parts`] and edits the JSON as well.
#[derive(Debug, Clone)]
pub struct WithRaw<T> {
    value: T,
    raw: serde_json::Value,
}

impl<T> WithRaw<T> {
    /// The decoded value, dropping the server's JSON.
    pub fn into_inner(self) -> T {
        self.value
    }

    /// The server's JSON as received.
    pub fn raw(&self) -> &serde_json::Value {
        &self.raw
    }

    /// The decoded value and the server's JSON.
    pub fn into_parts(self) -> (T, serde_json::Value) {
        (self.value, self.raw)
    }

    /// The part of the response under the wire key `key`, which `part` takes
    /// out of the decoded value. The raw JSON is `null` when the body has no
    /// `key`, so `key` must be the wire name of the field `part` reads.
    pub fn project<U>(self, key: &str, part: impl FnOnce(T) -> U) -> WithRaw<U> {
        let raw = match self.raw {
            serde_json::Value::Object(mut fields) => fields.remove(key),
            _ => None,
        };
        WithRaw {
            value: part(self.value),
            raw: raw.unwrap_or_default(),
        }
    }
}

impl<T> WithRaw<Vec<T>> {
    /// Each element paired with its own JSON, in order.
    pub fn into_items(self) -> Vec<WithRaw<T>> {
        let raws = match self.raw {
            serde_json::Value::Array(items) => items,
            _ => Vec::new(),
        };
        let mut raws = raws.into_iter();
        self.value
            .into_iter()
            .map(|value| WithRaw {
                value,
                raw: raws.next().unwrap_or_default(),
            })
            .collect()
    }
}

impl<T> FromIterator<WithRaw<T>> for WithRaw<Vec<T>> {
    fn from_iter<I: IntoIterator<Item = WithRaw<T>>>(items: I) -> Self {
        let (value, raw) = items.into_iter().map(WithRaw::into_parts).unzip();
        WithRaw {
            value,
            raw: serde_json::Value::Array(raw),
        }
    }
}

impl<T> Deref for WithRaw<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.value
    }
}

impl<'de, T: DeserializeOwned> Deserialize<'de> for WithRaw<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = serde_json::Value::deserialize(deserializer)?;
        let value = T::deserialize(&raw).map_err(D::Error::custom)?;
        Ok(Self { value, raw })
    }
}

impl<T> Serialize for WithRaw<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.raw.serialize(serializer)
    }
}

#[cfg(test)]
mod tests {
    #![expect(clippy::expect_used, reason = "tests fail by panicking")]

    use super::WithRaw;
    use serde_json::json;

    #[derive(Debug, serde::Deserialize, serde::Serialize)]
    struct Known {
        id: String,
    }

    #[derive(Debug, serde::Deserialize)]
    struct Wrapper {
        items: Vec<Known>,
    }

    #[test]
    fn serializes_fields_the_type_does_not_know() {
        let body = r#"{"id":"a","addedLater":{"x":1}}"#;
        let decoded: WithRaw<Known> = serde_json::from_str(body).expect("decodes");
        assert_eq!(decoded.id, "a");
        assert_eq!(
            serde_json::to_value(&decoded).expect("serializes"),
            json!({"id": "a", "addedLater": {"x": 1}})
        );
    }

    #[test]
    fn a_filtered_list_keeps_each_kept_element_raw() {
        let body = r#"{"items":[{"id":"a","n":1},{"id":"b","n":2}],"total":2}"#;
        let decoded: WithRaw<Wrapper> = serde_json::from_str(body).expect("decodes");
        let kept: WithRaw<Vec<Known>> = decoded
            .project("items", |w| w.items)
            .into_items()
            .into_iter()
            .filter(|k| k.id == "b")
            .collect();
        assert_eq!(
            serde_json::to_value(&kept).expect("serializes"),
            json!([{"id": "b", "n": 2}])
        );
    }

    #[test]
    fn rejects_a_body_the_type_cannot_decode() {
        let err =
            serde_json::from_str::<WithRaw<Known>>(r#"{"name":"a"}"#).expect_err("`id` is missing");
        assert!(err.to_string().contains("id"), "{err}");
    }
}
