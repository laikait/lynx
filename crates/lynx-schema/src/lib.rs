//! The shape of data that arrives from outside, following LPHP's schemas.
//!
//! ```
//! use lynx_schema::{Field, Schema};
//!
//! let schema = Schema::new()
//!     .field(Field::string("name").trim().length(1..=120))
//!     .field(Field::int("age").optional().range(0..=150));
//!
//! let input = serde_json::json!({ "name": " Ada ", "age": "36", "admin": true });
//! assert_eq!(schema.validate(&input).unwrap(), serde_json::json!({ "name": "Ada", "age": 36 }));
//! ```
//!
//! A field is required unless it says otherwise, every problem is reported at
//! once, and keys the schema does not declare are dropped. A constraint that
//! cannot apply to a type does not compile. A declaration that could never work
//! (a bad pattern, a field declared twice, a default that breaks its own rules)
//! panics where it is written.

use std::marker::PhantomData;
use std::ops::{Bound, RangeBounds, RangeInclusive};
use std::sync::Arc;

pub use lynx_core::Invalid;
use lynx_core::{Error, Result};
use regex::Regex;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Number, Value};

// A hostile body cannot make the list of problems grow without end.
const MAX_PROBLEMS: usize = 100;

type Check = Arc<dyn Fn(&Value) -> bool + Send + Sync>;

#[derive(Clone)]
enum Kind {
    Text,
    Integer,
    Float,
    Boolean,
    Object(Box<Schema>),
    List(Box<Spec>),
}

impl Kind {
    fn article(&self) -> &'static str {
        match self {
            Self::Text => "a string",
            Self::Integer => "an integer",
            Self::Float => "a number",
            Self::Boolean => "a boolean",
            Self::Object(_) => "an object",
            Self::List(_) => "a list",
        }
    }
}

#[derive(Clone)]
struct Spec {
    name: String,
    kind: Kind,
    required: bool,
    nullable: bool,
    trim: bool,
    default: Option<Value>,
    // Characters of a string or items of a list.
    min_size: Option<usize>,
    max_size: Option<usize>,
    min_int: Option<i64>,
    max_int: Option<i64>,
    min_float: Option<f64>,
    max_float: Option<f64>,
    pattern: Option<(Regex, String)>,
    choices: Vec<Value>,
    checks: Vec<(String, Check)>,
}

/// Marks a [`Field`] holding a string.
#[derive(Clone)]
pub struct Text;
/// Marks a [`Field`] holding a whole number.
#[derive(Clone)]
pub struct Integer;
/// Marks a [`Field`] holding any number.
#[derive(Clone)]
pub struct Float;
/// Marks a [`Field`] holding true or false.
#[derive(Clone)]
pub struct Boolean;
/// Marks a [`Field`] holding a nested object.
#[derive(Clone)]
pub struct Object;
/// Marks a [`Field`] holding a list.
#[derive(Clone)]
pub struct List;

/// One field: its type, whether it has to be there, and what has to be true of it.
#[derive(Clone)]
pub struct Field<K> {
    spec: Spec,
    kind: PhantomData<K>,
}

fn field<K>(name: &str, kind: Kind) -> Field<K> {
    Field {
        spec: Spec {
            name: name.to_owned(),
            kind,
            required: true,
            nullable: false,
            trim: false,
            default: None,
            min_size: None,
            max_size: None,
            min_int: None,
            max_int: None,
            min_float: None,
            max_float: None,
            pattern: None,
            choices: Vec::new(),
            checks: Vec::new(),
        },
        kind: PhantomData,
    }
}

impl Field<Text> {
    pub fn string(name: &str) -> Self {
        field(name, Kind::Text)
    }

    /// Removes surrounding space before anything is checked.
    pub fn trim(mut self) -> Self {
        self.spec.trim = true;
        self
    }

    /// In characters, such as `1..=120` or `8..`.
    pub fn length(mut self, range: impl RangeBounds<usize>) -> Self {
        (self.spec.min_size, self.spec.max_size) = sizes(&range);
        self
    }

    /// The whole value must match. A client is told it "must be {expectation}".
    pub fn pattern(mut self, pattern: &str, expectation: &str) -> Self {
        let regex = Regex::new(&format!("^(?:{pattern})$")).expect("the pattern of a field");
        self.spec.pattern = Some((regex, expectation.to_owned()));
        self
    }

    pub fn one_of<'a>(mut self, choices: impl IntoIterator<Item = &'a str>) -> Self {
        self.spec.choices = choices.into_iter().map(Value::from).collect();
        self
    }

    /// Anything else. A client is told it "must be {expectation}".
    pub fn check(mut self, expectation: &str, test: impl Fn(&str) -> bool + Send + Sync + 'static) -> Self {
        let test = move |value: &Value| value.as_str().is_some_and(&test);
        self.spec.checks.push((expectation.to_owned(), Arc::new(test)));
        self
    }
}

impl Field<Integer> {
    pub fn int(name: &str) -> Self {
        field(name, Kind::Integer)
    }

    /// Such as `0..=150` or `1..`.
    pub fn range(mut self, range: impl RangeBounds<i64>) -> Self {
        self.spec.min_int = match range.start_bound() {
            Bound::Included(n) => Some(*n),
            Bound::Excluded(n) => Some(n.saturating_add(1)),
            Bound::Unbounded => None,
        };
        self.spec.max_int = match range.end_bound() {
            Bound::Included(n) => Some(*n),
            Bound::Excluded(n) => Some(n.saturating_sub(1)),
            Bound::Unbounded => None,
        };
        assert!(
            ordered(self.spec.min_int, self.spec.max_int),
            "the range of a field is empty"
        );
        self
    }

    pub fn one_of(mut self, choices: impl IntoIterator<Item = i64>) -> Self {
        self.spec.choices = choices.into_iter().map(Value::from).collect();
        self
    }

    /// Anything else. A client is told it "must be {expectation}".
    pub fn check(mut self, expectation: &str, test: impl Fn(i64) -> bool + Send + Sync + 'static) -> Self {
        let test = move |value: &Value| value.as_i64().is_some_and(&test);
        self.spec.checks.push((expectation.to_owned(), Arc::new(test)));
        self
    }
}

impl Field<Float> {
    pub fn float(name: &str) -> Self {
        field(name, Kind::Float)
    }

    /// Both ends included.
    pub fn range(mut self, range: RangeInclusive<f64>) -> Self {
        let (min, max) = range.into_inner();
        assert!(min <= max, "the range of a field is empty");
        // An infinite end leaves that side open.
        self.spec.min_float = min.is_finite().then_some(min);
        self.spec.max_float = max.is_finite().then_some(max);
        self
    }

    /// Anything else. A client is told it "must be {expectation}".
    pub fn check(mut self, expectation: &str, test: impl Fn(f64) -> bool + Send + Sync + 'static) -> Self {
        let test = move |value: &Value| value.as_f64().is_some_and(&test);
        self.spec.checks.push((expectation.to_owned(), Arc::new(test)));
        self
    }
}

impl Field<Boolean> {
    pub fn bool(name: &str) -> Self {
        field(name, Kind::Boolean)
    }
}

impl Field<Object> {
    pub fn object(name: &str, schema: Schema) -> Self {
        field(name, Kind::Object(Box::new(schema)))
    }
}

impl Field<List> {
    /// A list whose every item `element` describes. The name of `element` is not used.
    pub fn list<E>(name: &str, element: Field<E>) -> Self {
        field(name, Kind::List(Box::new(element.spec)))
    }

    /// A list of objects.
    pub fn collection(name: &str, schema: Schema) -> Self {
        Self::list(name, Field::object(name, schema))
    }

    /// How many items, such as `..=10`.
    pub fn size(mut self, range: impl RangeBounds<usize>) -> Self {
        (self.spec.min_size, self.spec.max_size) = sizes(&range);
        self
    }
}

impl<K> Field<K> {
    /// The key may be absent.
    pub fn optional(mut self) -> Self {
        self.spec.required = false;
        self
    }

    /// The value may be null. Whether the key may be absent is a separate question.
    pub fn nullable(mut self) -> Self {
        self.spec.nullable = true;
        self
    }

    /// Used when the key is absent. It has to satisfy the field's own rules.
    pub fn default(mut self, value: impl Into<Value>) -> Self {
        self.spec.required = false;
        self.spec.default = Some(value.into());
        self
    }
}

fn ordered<T: PartialOrd>(min: Option<T>, max: Option<T>) -> bool {
    !matches!((min, max), (Some(min), Some(max)) if min > max)
}

fn sizes(range: &impl RangeBounds<usize>) -> (Option<usize>, Option<usize>) {
    let min = match range.start_bound() {
        Bound::Included(n) => Some(*n),
        Bound::Excluded(n) => Some(n.saturating_add(1)),
        Bound::Unbounded => None,
    };
    let max = match range.end_bound() {
        Bound::Included(n) => Some(*n),
        Bound::Excluded(n) => Some(n.checked_sub(1).expect("the size of a field is empty")),
        Bound::Unbounded => None,
    };
    assert!(ordered(min, max), "the size of a field is empty");
    (min, max)
}

/// The fields of a piece of data. Building one compiles its patterns, so keep it
/// in a `LazyLock` rather than building it for every request.
#[derive(Clone, Default)]
pub struct Schema {
    fields: Vec<Spec>,
}

impl Schema {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn field<K>(mut self, field: Field<K>) -> Self {
        let spec = field.spec;
        assert!(
            self.fields.iter().all(|f| f.name != spec.name),
            "field \"{}\" is declared twice",
            spec.name
        );
        if let Some(default) = &spec.default {
            let mut problems = Invalid::default();
            spec.apply(default, &spec.name, &mut problems);
            assert!(problems.is_empty(), "the default of a field: {problems}");
        }
        self.fields.push(spec);
        self
    }

    /// The names of the fields that have to be there: not optional, and with no default.
    pub fn required(&self) -> Vec<&str> {
        self.fields
            .iter()
            .filter(|f| f.required && f.default.is_none())
            .map(|f| f.name.as_str())
            .collect()
    }

    /// The data converted and cleaned, or everything wrong with it.
    pub fn validate(&self, data: &Value) -> Result<Value, Invalid> {
        let mut problems = Invalid::default();
        let shaped = match data.as_object() {
            Some(data) => self.shape(data, "", &mut problems),
            None => {
                problems.add("", "must be an object");
                Map::new()
            }
        };
        if problems.is_empty() {
            Ok(Value::Object(shaped))
        } else {
            Err(problems)
        }
    }

    /// `validate`, into a type of your own. [`Error::Invalid`] is the sender's
    /// fault; a `T` that does not match the schema is the application's.
    pub fn deserialize<T: DeserializeOwned>(&self, data: &Value) -> Result<T> {
        let shaped = self.validate(data).map_err(Error::Invalid)?;
        serde_json::from_value(shaped).map_err(Error::internal)
    }

    /// A value you already hold, checked and cleaned as data from outside is.
    pub fn check<T: Serialize + DeserializeOwned>(&self, value: &T) -> Result<T> {
        self.deserialize(&serde_json::to_value(value).map_err(Error::internal)?)
    }

    /// The fields of a submitted form as data for this schema. A list takes
    /// every value of its name (or `name[]`), anything else the first. A box
    /// left blank counts as absent. Forms have no nested objects.
    pub fn form(&self, pairs: &[(String, String)]) -> Value {
        let mut data = Map::new();
        for spec in &self.fields {
            let list = matches!(spec.kind, Kind::List(_));
            let mut values = pairs
                .iter()
                .filter(|(name, _)| *name == spec.name || (list && name.strip_suffix("[]") == Some(&spec.name)))
                .map(|(_, value)| value);
            let value = if list {
                let items: Vec<Value> = values.filter(|v| !v.is_empty()).map(|v| v.as_str().into()).collect();
                (!items.is_empty()).then_some(Value::Array(items))
            } else {
                values
                    .next()
                    .filter(|v| !(if spec.trim { v.trim() } else { v.as_str() }).is_empty())
                    .map(|v| v.as_str().into())
            };
            if let Some(value) = value {
                data.insert(spec.name.clone(), value);
            }
        }
        Value::Object(data)
    }

    fn shape(&self, data: &Map<String, Value>, path: &str, problems: &mut Invalid) -> Map<String, Value> {
        let mut shaped = Map::new();
        for spec in &self.fields {
            let path = join(path, &spec.name);
            match data.get(&spec.name) {
                Some(value) => {
                    shaped.insert(spec.name.clone(), spec.apply(value, &path, problems));
                }
                None => match &spec.default {
                    Some(default) => {
                        shaped.insert(spec.name.clone(), default.clone());
                    }
                    None if spec.required => report(problems, &path, "is required"),
                    None => {}
                },
            }
        }
        shaped
    }
}

fn join(path: &str, name: &str) -> String {
    if path.is_empty() {
        name.to_owned()
    } else {
        format!("{path}.{name}")
    }
}

fn report(problems: &mut Invalid, path: &str, message: impl Into<String>) {
    if problems.len() < MAX_PROBLEMS {
        problems.add(path, message);
    }
}

fn plural(count: usize, noun: &str) -> String {
    format!("{count} {noun}{}", if count == 1 { "" } else { "s" })
}

// Only where there is exactly one reading of the value.
fn convert(kind: &Kind, value: &Value) -> Option<Value> {
    match (kind, value) {
        (Kind::Text, Value::String(_)) => Some(value.clone()),
        (Kind::Text, Value::Number(n)) => Some(n.to_string().into()),
        (Kind::Integer, Value::Number(n)) => n.as_i64().map(Value::from),
        // `parse` would also take "+4".
        (Kind::Integer, Value::String(s)) if !s.starts_with('+') => s.parse::<i64>().ok().map(Value::from),
        (Kind::Float, Value::Number(n)) => n.as_f64().map(Value::from),
        // Neither "inf" nor "NaN" is a number here.
        (Kind::Float, Value::String(s)) => s.parse::<f64>().ok().and_then(Number::from_f64).map(Value::Number),
        (Kind::Boolean, Value::Bool(_)) => Some(value.clone()),
        (Kind::Boolean, Value::Number(n)) => match n.as_i64() {
            Some(0) => Some(false.into()),
            Some(1) => Some(true.into()),
            _ => None,
        },
        (Kind::Boolean, Value::String(s)) => match s.to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Some(true.into()),
            "0" | "false" | "no" | "off" => Some(false.into()),
            _ => None,
        },
        (Kind::Object(_), Value::Object(_)) | (Kind::List(_), Value::Array(_)) => Some(value.clone()),
        _ => None,
    }
}

impl Spec {
    // Converting and checking in one pass: what is returned is what was checked.
    fn apply(&self, value: &Value, path: &str, problems: &mut Invalid) -> Value {
        if value.is_null() {
            if !self.nullable {
                report(problems, path, "must not be null");
            }
            return Value::Null;
        }
        let Some(mut converted) = convert(&self.kind, value) else {
            report(problems, path, format!("must be {}", self.kind.article()));
            return Value::Null;
        };
        match (&self.kind, &mut converted) {
            (Kind::Object(schema), Value::Object(data)) => {
                return Value::Object(schema.shape(data, path, problems));
            }
            (Kind::List(element), Value::Array(items)) => {
                // An oversized list is refused without reading all of it.
                if self.max_size.is_some_and(|max| items.len() > max) {
                    self.measure(&converted, path, problems);
                    return Value::Null;
                }
                for (index, item) in items.iter_mut().enumerate() {
                    if problems.len() >= MAX_PROBLEMS {
                        break;
                    }
                    *item = element.apply(item, &format!("{path}.{index}"), problems);
                }
            }
            (Kind::Text, Value::String(text)) if self.trim => *text = text.trim().to_owned(),
            _ => {}
        }
        self.measure(&converted, path, problems);
        converted
    }

    fn measure(&self, value: &Value, path: &str, problems: &mut Invalid) {
        let size = match value {
            Value::String(text) => Some((text.chars().count(), "character", "must be", " long")),
            Value::Array(items) => Some((items.len(), "item", "must have", "")),
            _ => None,
        };
        if let Some((size, noun, verb, tail)) = size {
            if let Some(min) = self.min_size.filter(|min| size < *min) {
                report(problems, path, format!("{verb} at least {}{tail}", plural(min, noun)));
            }
            if let Some(max) = self.max_size.filter(|max| size > *max) {
                report(problems, path, format!("{verb} at most {}{tail}", plural(max, noun)));
            }
        }
        if let Some(number) = value.as_i64() {
            if let Some(min) = self.min_int.filter(|min| number < *min) {
                report(problems, path, format!("must be at least {min}"));
            }
            if let Some(max) = self.max_int.filter(|max| number > *max) {
                report(problems, path, format!("must be at most {max}"));
            }
        }
        if let Some(number) = value.as_f64() {
            if let Some(min) = self.min_float.filter(|min| number < *min) {
                report(problems, path, format!("must be at least {min}"));
            }
            if let Some(max) = self.max_float.filter(|max| number > *max) {
                report(problems, path, format!("must be at most {max}"));
            }
        }
        if !self.choices.is_empty() && !self.choices.contains(value) {
            let choices: Vec<String> = self
                .choices
                .iter()
                .map(|c| c.as_str().map_or_else(|| c.to_string(), str::to_owned))
                .collect();
            report(problems, path, format!("must be one of: {}", choices.join(", ")));
        }
        if let Some((regex, expectation)) = &self.pattern
            && !value.as_str().is_some_and(|text| regex.is_match(text))
        {
            report(problems, path, format!("must be {expectation}"));
        }
        for (expectation, test) in &self.checks {
            if !test(value) {
                report(problems, path, format!("must be {expectation}"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn problems(schema: &Schema, data: Value) -> String {
        schema.validate(&data).unwrap_err().to_string()
    }

    #[test]
    fn converts_only_where_there_is_one_reading() {
        let schema = Schema::new()
            .field(Field::int("i").optional())
            .field(Field::float("f").optional())
            .field(Field::bool("b").optional())
            .field(Field::string("s").optional());
        let good = json!({ "i": "-42", "f": "1.5", "b": "ON", "s": 7 });
        assert_eq!(
            schema.validate(&good).unwrap(),
            json!({ "i": -42, "f": 1.5, "b": true, "s": "7" })
        );
        for (name, bad) in [
            ("i", json!("42.5")),
            ("i", json!(" 42")),
            ("i", json!("+4")),
            ("i", json!(42.0)),
            ("i", json!(u64::MAX)),
            ("f", json!("inf")),
            ("f", json!("NaN")),
            ("b", json!(2)),
            ("b", json!("")),
            ("s", json!(true)),
            ("s", json!(["a"])),
        ] {
            let data = Value::Object([(name.to_owned(), bad.clone())].into_iter().collect());
            assert!(schema.validate(&data).is_err(), "{name} = {bad}");
        }
    }

    #[test]
    fn presence_null_and_defaults_are_separate() {
        let schema = Schema::new()
            .field(Field::string("required"))
            .field(Field::string("optional").optional())
            .field(Field::string("nullable").nullable())
            .field(Field::int("defaulted").default(5));

        assert_eq!(
            schema.validate(&json!({ "required": "x", "nullable": null })).unwrap(),
            json!({ "required": "x", "nullable": null, "defaulted": 5 })
        );
        assert_eq!(
            problems(&schema, json!({ "optional": null })),
            "nullable is required; optional must not be null; required is required"
        );
        assert_eq!(problems(&schema, json!([])), "must be an object");
    }

    #[test]
    fn every_problem_is_reported_with_its_path() {
        let address = Schema::new().field(Field::string("postcode").pattern("[0-9]{4}", "four digits"));
        let schema = Schema::new()
            .field(Field::string("name").length(1..=3))
            .field(Field::int("age").range(18..))
            .field(Field::float("rate").range(0.0..=1.0))
            .field(Field::string("state").one_of(["on", "off"]))
            .field(Field::string("email").check("an email address", |v| v.contains('@')))
            .field(Field::object("address", address.clone()))
            .field(Field::collection("others", address))
            .field(Field::list("tags", Field::string("tag").length(2..)).size(..=2));

        let data = json!({
            "name": "long name", "age": 3, "rate": 2, "state": "maybe", "email": "ada",
            "address": { "postcode": "12345" }, "others": [{ "postcode": "1234" }, {}], "tags": ["a", "b", "c"],
        });
        assert_eq!(
            problems(&schema, data),
            "address.postcode must be four digits; age must be at least 18; email must be an email address; \
             name must be at most 3 characters long; others.1.postcode is required; rate must be at most 1; \
             state must be one of: on, off; tags must have at most 2 items"
        );
    }

    #[test]
    fn a_list_of_problems_stops_growing() {
        let schema = Schema::new().field(Field::list("n", Field::int("n")));
        let data = json!({ "n": vec!["x"; 5000] });
        assert_eq!(schema.validate(&data).unwrap_err().len(), MAX_PROBLEMS);
    }

    #[test]
    fn forms_give_lists_every_value_and_drop_blank_boxes() {
        let schema = Schema::new()
            .field(Field::string("title").trim())
            .field(Field::int("count").optional())
            .field(Field::list("tag", Field::string("tag")).optional())
            .field(Field::bool("agree").default(false));
        let pairs: Vec<(String, String)> = [
            ("title", "  "),
            ("title", "second is ignored"),
            ("count", ""),
            ("tag[]", "a"),
            ("tag", "b"),
            ("_token", "x"),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .into();

        let data = schema.form(&pairs);

        assert_eq!(data, json!({ "tag": ["a", "b"] }));
        assert_eq!(problems(&schema, data), "title is required");
    }

    #[test]
    #[should_panic(expected = "the default of a field")]
    fn a_default_that_breaks_its_own_rules_panics() {
        let _ = Schema::new().field(Field::int("n").range(1..).default(0));
    }
}
