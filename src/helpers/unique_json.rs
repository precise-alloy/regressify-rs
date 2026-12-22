use serde::Deserialize;
use serde_json::Value;

/// A JSON-compatible value that rejects objects with repeated keys instead of keeping the last.
///
/// Works with any serde format, so YAML and JSON documents that are parsed generically
/// before strict deserialization keep the duplicate-property errors typed parsing gives.
pub(crate) struct UniqueJsonValue(pub Value);

impl<'de> Deserialize<'de> for UniqueJsonValue {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::deserialize_value(deserializer, false)
    }
}

impl UniqueJsonValue {
    #[cfg(feature = "desktop")]
    pub fn from_yaml_data(source: &str) -> Result<Self, serde_yaml::Error> {
        Self::deserialize_value(serde_yaml::Deserializer::from_str(source), true)
    }

    fn deserialize_value<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
        data: bool,
    ) -> Result<Self, D::Error> {
        #[derive(Clone, Copy)]
        struct Visitor {
            data: bool,
            root: bool,
        }

        impl<'de> serde::de::DeserializeSeed<'de> for Visitor {
            type Value = Value;

            fn deserialize<D: serde::Deserializer<'de>>(
                self,
                deserializer: D,
            ) -> Result<Value, D::Error> {
                deserializer.deserialize_any(self)
            }
        }

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Value;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a value with unique object properties")
            }
            fn visit_unit<E: serde::de::Error>(self) -> Result<Value, E> {
                Ok(Value::Null)
            }
            // Empty and comment-only YAML fragments use visit_none when a
            // structured field is cleared. Match serde_json::Value's null.
            fn visit_none<E: serde::de::Error>(self) -> Result<Value, E> {
                Ok(Value::Null)
            }
            fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<Value, E> {
                Ok(Value::Bool(value))
            }
            fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<Value, E> {
                Ok(value.into())
            }
            fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<Value, E> {
                Ok(value.into())
            }
            fn visit_f64<E: serde::de::Error>(self, value: f64) -> Result<Value, E> {
                // Data files keep their YAML source. Match the previous JSON
                // view there, but never turn an invalid header into a removal.
                if self.data && !value.is_finite() {
                    return Ok(Value::Null);
                }
                serde_json::Number::from_f64(value)
                    .map(Value::Number)
                    .ok_or_else(|| E::custom("Invalid JSON number"))
            }
            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Value, E> {
                Ok(Value::String(value.into()))
            }
            fn visit_string<E: serde::de::Error>(self, value: String) -> Result<Value, E> {
                Ok(Value::String(value))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut sequence: A,
            ) -> Result<Value, A::Error> {
                let mut values = Vec::new();
                while let Some(value) = sequence.next_element_seed(Visitor {
                    root: false,
                    ..self
                })? {
                    values.push(value);
                }
                Ok(Value::Array(values))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Value, A::Error> {
                let mut values = serde_json::Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    if values.contains_key(&key) {
                        // Reject before Value can collapse a property that Fields would erase.
                        return Err(serde::de::Error::custom(format!("duplicate field `{key}`")));
                    }
                    // Suite profiles and desktop drafts read this tree before typed
                    // validation. A duplicate key inside a header can itself be private.
                    let child = Visitor {
                        // Nested Data keys can share a setting's name without being settings.
                        data: self.data && !(self.root && key == "requestOverrides"),
                        root: false,
                    };
                    let value = map.next_value_seed(child).map_err(|error| {
                        if key == "requestOverrides" {
                            serde::de::Error::custom(
                                "invalid value or duplicate field in requestOverrides",
                            )
                        } else {
                            error
                        }
                    })?;
                    values.insert(key, value);
                }
                Ok(Value::Object(values))
            }
        }
        deserializer
            .deserialize_any(Visitor { data, root: true })
            .map(Self)
    }
}
