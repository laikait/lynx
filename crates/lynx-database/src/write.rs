//! Types of your own into columns, with `serde`: the other direction of `read`.

use lynx_core::{Error, Result};
use serde::Serialize;
use serde::ser::{Error as _, Impossible, SerializeSeq, SerializeStruct, Serializer};

// serde's plain message-only error, which serves both directions.
use serde::de::value::Error as Unfit;

use crate::Value;

/// The fields of a struct as (column, value). An enum without data is stored as
/// its name and a `Vec<u8>` as bytes; anything nested is refused.
pub(crate) fn columns<T: Serialize>(model: &T) -> Result<Vec<(String, Value)>> {
    // The message names fields and never the values in them.
    model
        .serialize(Fields)
        .map_err(|e| Error::internal(format!("the model cannot be written: {e}")))
}

fn unfit<T>() -> Result<T, Unfit> {
    Err(Unfit::custom("not a column value"))
}

// Every method of `Serializer` a type may call that is not accepted.
macro_rules! refuse {
    ($($method:ident($($argument:ty),*)),* $(,)?) => {$(
        fn $method(self $(, _: $argument)*) -> Result<Self::Ok, Unfit> {
            unfit()
        }
    )*};
}

macro_rules! refuse_compound {
    ($($method:ident($($argument:ty),*) -> $kind:ident),* $(,)?) => {$(
        fn $method(self $(, _: $argument)*) -> Result<Self::$kind, Unfit> {
            unfit()
        }
    )*};
}

macro_rules! refuse_variants {
    () => {
        fn serialize_newtype_variant<T: ?Sized + Serialize>(
            self,
            _: &'static str,
            _: u32,
            _: &'static str,
            _: &T,
        ) -> Result<Self::Ok, Unfit> {
            unfit()
        }

        refuse_compound!(
            serialize_tuple(usize) -> SerializeTuple,
            serialize_tuple_struct(&'static str, usize) -> SerializeTupleStruct,
            serialize_tuple_variant(&'static str, u32, &'static str, usize) -> SerializeTupleVariant,
            serialize_map(Option<usize>) -> SerializeMap,
            serialize_struct_variant(&'static str, u32, &'static str, usize) -> SerializeStructVariant,
        );
    };
}

// The model itself, which must be a struct with named fields.
struct Fields;

struct Collected(Vec<(String, Value)>);

impl Serializer for Fields {
    type Ok = Vec<(String, Value)>;
    type Error = Unfit;
    type SerializeSeq = Impossible<Self::Ok, Unfit>;
    type SerializeTuple = Impossible<Self::Ok, Unfit>;
    type SerializeTupleStruct = Impossible<Self::Ok, Unfit>;
    type SerializeTupleVariant = Impossible<Self::Ok, Unfit>;
    type SerializeMap = Impossible<Self::Ok, Unfit>;
    type SerializeStruct = Collected;
    type SerializeStructVariant = Impossible<Self::Ok, Unfit>;

    fn serialize_struct(self, _: &'static str, len: usize) -> Result<Collected, Unfit> {
        Ok(Collected(Vec::with_capacity(len)))
    }

    refuse!(
        serialize_bool(bool),
        serialize_i8(i8),
        serialize_i16(i16),
        serialize_i32(i32),
        serialize_i64(i64),
        serialize_u8(u8),
        serialize_u16(u16),
        serialize_u32(u32),
        serialize_u64(u64),
        serialize_f32(f32),
        serialize_f64(f64),
        serialize_char(char),
        serialize_str(&str),
        serialize_bytes(&[u8]),
        serialize_none(),
        serialize_unit(),
        serialize_unit_struct(&'static str),
        serialize_unit_variant(&'static str, u32, &'static str),
    );

    fn serialize_some<T: ?Sized + Serialize>(self, _: &T) -> Result<Self::Ok, Unfit> {
        unfit()
    }

    fn serialize_newtype_struct<T: ?Sized + Serialize>(self, _: &'static str, _: &T) -> Result<Self::Ok, Unfit> {
        unfit()
    }

    refuse_compound!(serialize_seq(Option<usize>) -> SerializeSeq);
    refuse_variants!();
}

impl SerializeStruct for Collected {
    type Ok = Vec<(String, Value)>;
    type Error = Unfit;

    fn serialize_field<T: ?Sized + Serialize>(&mut self, name: &'static str, value: &T) -> Result<(), Unfit> {
        let value = value
            .serialize(Cell)
            .map_err(|_| Unfit::custom(format!("field \"{name}\" is not a column value")))?;
        self.0.push((name.to_owned(), value));
        Ok(())
    }

    fn end(self) -> Result<Self::Ok, Unfit> {
        Ok(self.0)
    }
}

// One field.
struct Cell;

macro_rules! accept {
    ($($method:ident($source:ty) => $variant:ident),* $(,)?) => {$(
        fn $method(self, value: $source) -> Result<Value, Unfit> {
            Ok(Value::$variant(value.into()))
        }
    )*};
}

impl Serializer for Cell {
    type Ok = Value;
    type Error = Unfit;
    type SerializeSeq = Bytes;
    type SerializeTuple = Impossible<Value, Unfit>;
    type SerializeTupleStruct = Impossible<Value, Unfit>;
    type SerializeTupleVariant = Impossible<Value, Unfit>;
    type SerializeMap = Impossible<Value, Unfit>;
    type SerializeStruct = Impossible<Value, Unfit>;
    type SerializeStructVariant = Impossible<Value, Unfit>;

    accept!(
        serialize_bool(bool) => Bool,
        serialize_i8(i8) => Int,
        serialize_i16(i16) => Int,
        serialize_i32(i32) => Int,
        serialize_i64(i64) => Int,
        serialize_u8(u8) => Int,
        serialize_u16(u16) => Int,
        serialize_u32(u32) => Int,
        serialize_f32(f32) => Float,
        serialize_f64(f64) => Float,
        serialize_char(char) => Text,
        serialize_str(&str) => Text,
    );

    fn serialize_u64(self, value: u64) -> Result<Value, Unfit> {
        i64::try_from(value).map(Value::Int).map_err(Unfit::custom)
    }

    fn serialize_bytes(self, value: &[u8]) -> Result<Value, Unfit> {
        Ok(Value::Bytes(value.to_vec()))
    }

    fn serialize_none(self) -> Result<Value, Unfit> {
        Ok(Value::Null)
    }

    fn serialize_unit(self) -> Result<Value, Unfit> {
        Ok(Value::Null)
    }

    fn serialize_some<T: ?Sized + Serialize>(self, value: &T) -> Result<Value, Unfit> {
        value.serialize(self)
    }

    fn serialize_newtype_struct<T: ?Sized + Serialize>(self, _: &'static str, value: &T) -> Result<Value, Unfit> {
        value.serialize(self)
    }

    fn serialize_unit_variant(self, _: &'static str, _: u32, variant: &'static str) -> Result<Value, Unfit> {
        Ok(Value::Text(variant.to_owned()))
    }

    fn serialize_seq(self, len: Option<usize>) -> Result<Bytes, Unfit> {
        Ok(Bytes(Vec::with_capacity(len.unwrap_or(0))))
    }

    refuse!(serialize_unit_struct(&'static str));
    refuse_compound!(serialize_struct(&'static str, usize) -> SerializeStruct);
    refuse_variants!();
}

// A `Vec<u8>` arrives as a sequence; any other element is refused.
struct Bytes(Vec<u8>);

impl SerializeSeq for Bytes {
    type Ok = Value;
    type Error = Unfit;

    fn serialize_element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Unfit> {
        self.0.push(value.serialize(Byte)?);
        Ok(())
    }

    fn end(self) -> Result<Value, Unfit> {
        Ok(Value::Bytes(self.0))
    }
}

struct Byte;

impl Serializer for Byte {
    type Ok = u8;
    type Error = Unfit;
    type SerializeSeq = Impossible<u8, Unfit>;
    type SerializeTuple = Impossible<u8, Unfit>;
    type SerializeTupleStruct = Impossible<u8, Unfit>;
    type SerializeTupleVariant = Impossible<u8, Unfit>;
    type SerializeMap = Impossible<u8, Unfit>;
    type SerializeStruct = Impossible<u8, Unfit>;
    type SerializeStructVariant = Impossible<u8, Unfit>;

    fn serialize_u8(self, value: u8) -> Result<u8, Unfit> {
        Ok(value)
    }

    refuse!(
        serialize_bool(bool),
        serialize_i8(i8),
        serialize_i16(i16),
        serialize_i32(i32),
        serialize_i64(i64),
        serialize_u16(u16),
        serialize_u32(u32),
        serialize_u64(u64),
        serialize_f32(f32),
        serialize_f64(f64),
        serialize_char(char),
        serialize_str(&str),
        serialize_bytes(&[u8]),
        serialize_none(),
        serialize_unit(),
        serialize_unit_struct(&'static str),
        serialize_unit_variant(&'static str, u32, &'static str),
    );

    fn serialize_some<T: ?Sized + Serialize>(self, _: &T) -> Result<u8, Unfit> {
        unfit()
    }

    fn serialize_newtype_struct<T: ?Sized + Serialize>(self, _: &'static str, _: &T) -> Result<u8, Unfit> {
        unfit()
    }

    refuse_compound!(
        serialize_seq(Option<usize>) -> SerializeSeq,
        serialize_struct(&'static str, usize) -> SerializeStruct,
    );
    refuse_variants!();
}
