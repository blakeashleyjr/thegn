//! Small compatibility model for schemas consumed by config validation.
//!
//! Schemars 1 exposes schemas as JSON values. This narrow model preserves the
//! Draft 7 fields the validators use without relying on Schemars' removed
//! 0.8 schema object types.

use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub(crate) enum Schema {
    Bool(bool),
    Object(SchemaObject),
}

#[derive(Debug, Clone, Default)]
pub(crate) struct RootSchema {
    pub(crate) schema: SchemaObject,
    pub(crate) definitions: BTreeMap<String, Schema>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct SchemaObject {
    pub(crate) reference: Option<String>,
    pub(crate) instance_type: Option<SingleOrVec<InstanceType>>,
    pub(crate) enum_values: Option<Vec<Value>>,
    pub(crate) subschemas: Option<Box<SubschemaValidation>>,
    pub(crate) object: Option<ObjectValidation>,
    pub(crate) array: Option<Box<ArrayValidation>>,
    pub(crate) number: Option<NumberValidation>,
    pub(crate) extensions: BTreeMap<String, Value>,
}

impl<'de> Deserialize<'de> for SchemaObject {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut fields = BTreeMap::<String, Value>::deserialize(deserializer)?;
        let reference = fields
            .remove("$ref")
            .and_then(|value| value.as_str().map(str::to_owned));
        let instance_type = take(&mut fields, "type")?;
        let enum_values = take(&mut fields, "enum")?;
        let all_of = take(&mut fields, "allOf")?;
        let any_of = take(&mut fields, "anyOf")?;
        let one_of = take(&mut fields, "oneOf")?;
        let subschemas = (all_of.is_some() || any_of.is_some() || one_of.is_some()).then_some(
            Box::new(SubschemaValidation {
                all_of,
                any_of,
                one_of,
            }),
        );
        let has_properties = fields.contains_key("properties");
        let properties =
            take::<BTreeMap<String, Schema>, _>(&mut fields, "properties")?.unwrap_or_default();
        let has_additional_properties = fields.contains_key("additionalProperties");
        let additional_properties = take(&mut fields, "additionalProperties")?.map(Box::new);
        let object = (has_properties || has_additional_properties).then_some(ObjectValidation {
            properties,
            additional_properties,
        });
        let items = take(&mut fields, "items")?;
        let array = items.map(|items| Box::new(ArrayValidation { items }));
        let maximum = fields.remove("maximum").and_then(|value| value.as_f64());
        let number = maximum.map(|maximum| NumberValidation {
            maximum: Some(maximum),
        });
        Ok(Self {
            reference,
            instance_type,
            enum_values,
            subschemas,
            object,
            array,
            number,
            extensions: fields,
        })
    }
}

fn take<T: serde::de::DeserializeOwned, E: serde::de::Error>(
    fields: &mut BTreeMap<String, Value>,
    key: &str,
) -> Result<Option<T>, E> {
    fields
        .remove(key)
        .map(serde_json::from_value)
        .transpose()
        .map_err(E::custom)
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub(crate) enum SingleOrVec<T> {
    Single(T),
    Vec(Vec<T>),
}

impl<T> From<T> for SingleOrVec<T> {
    fn from(value: T) -> Self {
        Self::Single(value)
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum InstanceType {
    Null,
    Boolean,
    Object,
    Array,
    Number,
    Integer,
    String,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ObjectValidation {
    pub(crate) properties: BTreeMap<String, Schema>,
    pub(crate) additional_properties: Option<Box<Schema>>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ArrayValidation {
    pub(crate) items: Option<SingleOrVec<Schema>>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct NumberValidation {
    pub(crate) maximum: Option<f64>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct SubschemaValidation {
    pub(crate) all_of: Option<Vec<Schema>>,
    pub(crate) any_of: Option<Vec<Schema>>,
    pub(crate) one_of: Option<Vec<Schema>>,
}

impl RootSchema {
    pub(crate) fn for_type<T: schemars::JsonSchema>() -> Self {
        let generated = schemars::generate::SchemaSettings::draft07()
            .into_generator()
            .into_root_schema_for::<T>()
            .to_value();
        // `to_value` already hands us an owned tree: destructure it rather
        // than deep-cloning the whole generated schema (every definition of a
        // type as large as `Config`) just to take ownership of its map.
        let Value::Object(mut fields) = generated else {
            panic!("root schema object");
        };
        let definitions = fields
            .remove("definitions")
            .map(serde_json::from_value)
            .transpose()
            .expect("definitions are schema nodes")
            .unwrap_or_default();
        let schema =
            serde_json::from_value(Value::Object(fields)).expect("root schema fields are valid");
        Self {
            schema,
            definitions,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(schemars::JsonSchema)]
    #[allow(dead_code)]
    struct Inner {
        limit: u8,
    }

    #[derive(schemars::JsonSchema)]
    #[allow(dead_code)]
    struct Outer {
        name: String,
        inner: Inner,
    }

    /// `for_type` takes ownership of the generated tree instead of cloning
    /// it; the split into root fields and `definitions` must be unchanged.
    #[test]
    fn for_type_splits_root_fields_from_definitions() {
        let root = RootSchema::for_type::<Outer>();
        let object = root.schema.object.as_ref().expect("root has properties");
        assert!(object.properties.contains_key("name"));
        let inner = object.properties.get("inner").expect("inner property");
        let Schema::Object(inner) = inner else {
            panic!("inner is a schema object");
        };
        let reference = inner.reference.as_deref().expect("inner is a $ref");
        let name = reference.rsplit('/').next().expect("ref has a name");
        let Some(Schema::Object(def)) = root.definitions.get(name) else {
            panic!("definition {name} resolved from {reference}");
        };
        let limit = def.object.as_ref().expect("Inner has properties");
        assert!(limit.properties.contains_key("limit"));
        assert!(
            !root.schema.extensions.contains_key("definitions"),
            "definitions must be lifted out of the root fields"
        );
    }
}
