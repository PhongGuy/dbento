#![cfg_attr(
    not(test),
    expect(dead_code, reason = "wired into pg_tree_reach later")
)]
//! The reach walk streamed over a tree's derived `Serialize`, with no `serde_json::Value`
//! copy. It sees the keys `serde_json::to_value` would produce, in the same order, and
//! applies the same rules as the JSON walk; any shape it cannot mirror fails closed.

use std::fmt;

use pg_query::protobuf::SubLinkType;
use serde::Serialize;
use serde::ser::{
    self, SerializeMap, SerializeSeq, SerializeStruct, SerializeStructVariant, SerializeTuple,
    SerializeTupleStruct, SerializeTupleVariant, Serializer,
};

use super::PgReach;

/// The walk failed to read a name or met a shape it cannot mirror; the caller fails closed.
#[derive(Debug)]
pub(super) struct Unreadable;

impl fmt::Display for Unreadable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("unreadable reach tree")
    }
}

impl std::error::Error for Unreadable {}

impl ser::Error for Unreadable {
    fn custom<T: fmt::Display>(_: T) -> Self {
        Unreadable
    }
}

/// The reach of `value` and the CTE names it defines, before CTE filtering, or `None` when
/// the walk meets a shape it cannot read.
pub(super) fn reach_of<T: Serialize + ?Sized>(value: &T) -> Option<(PgReach, Vec<String>)> {
    let mut walker = Walker {
        reach: PgReach::default(),
        ctes: Vec::new(),
    };
    value.serialize(&mut walker).ok()?;
    Some((walker.reach, walker.ctes))
}

/// Rule key -> fields that rule reads. Every other key is only walked.
const RULES: [(&str, &[&str]); 12] = [
    ("FuncCall", &["funcname"]),
    ("AExpr", &["name"]),
    ("SubLink", &["oper_name", "sub_link_type"]),
    ("SortBy", &["use_op"]),
    ("JoinExpr", &["is_natural", "using_clause"]),
    ("CaseExpr", &["arg"]),
    ("RangeVar", &["schemaname", "relname"]),
    ("TypeName", &["names"]),
    ("type_name", &["names"]),
    ("ColumnRef", &["fields"]),
    ("AIndirection", &["indirection"]),
    ("CommonTableExpr", &["ctename"]),
];

fn rule(key: &str) -> Option<&'static [&'static str]> {
    RULES
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, wanted)| *wanted)
}

/// What one field of a matched node reads as, mirroring `serde_json::Value` indexing.
#[derive(Debug, Default)]
enum Field {
    /// Missing, None, unit, unit struct or a non-finite float.
    #[default]
    Null,
    Bool(bool),
    /// Any integer that fits i64.
    Int(i64),
    /// A str, char or unit variant name.
    Str(String),
    /// A seq, tuple or bytes; `strings` are the items that read as names.
    List {
        len: usize,
        strings: Vec<String>,
    },
    /// A struct, map, non-unit variant, finite float or u64 above i64::MAX.
    Other,
}

impl Field {
    fn strings(&self) -> &[String] {
        match self {
            Field::List { strings, .. } => strings,
            Field::Null | Field::Bool(_) | Field::Int(_) | Field::Str(_) | Field::Other => &[],
        }
    }

    /// A dotted name as (schema, name); a catalog prefix is dropped. Fails past three parts
    /// or for a part that is not a plain name.
    fn qualified(&self) -> Result<(String, String), Unreadable> {
        let Field::List { len, strings } = self else {
            return Err(Unreadable);
        };
        if strings.len() != *len {
            return Err(Unreadable);
        }
        match strings.as_slice() {
            [name] => Ok((String::new(), name.clone())),
            [schema, name] | [_, schema, name] => Ok((schema.clone(), name.clone())),
            _ => Err(Unreadable),
        }
    }

    fn string(&self) -> Result<String, Unreadable> {
        match self {
            Field::Str(s) => Ok(s.clone()),
            Field::Null | Field::Bool(_) | Field::Int(_) | Field::List { .. } | Field::Other => {
                Err(Unreadable)
            }
        }
    }

    fn is_true(&self) -> bool {
        matches!(self, Field::Bool(true))
    }

    fn is_int(&self, n: i64) -> bool {
        matches!(self, Field::Int(i) if *i == n)
    }

    fn is_null(&self) -> bool {
        matches!(self, Field::Null)
    }

    fn is_nonempty_list(&self) -> bool {
        matches!(self, Field::List { len, .. } if *len > 0)
    }

    /// An integer as JSON would hold it: i64 when it fits, a plain number up to u64::MAX,
    /// and beyond that a value serde_json refuses.
    fn int(v: i128) -> Result<Field, Unreadable> {
        if let Ok(i) = i64::try_from(v) {
            Ok(Field::Int(i))
        } else if u64::try_from(v).is_ok() {
            Ok(Field::Other)
        } else {
            Err(Unreadable)
        }
    }

    fn uint(v: u128) -> Result<Field, Unreadable> {
        i128::try_from(v)
            .map_err(|_| Unreadable)
            .and_then(Field::int)
    }

    fn float(v: f64) -> Field {
        if v.is_finite() {
            Field::Other
        } else {
            Field::Null
        }
    }
}

/// A matched node: whether it reads as a JSON object, and the fields its rule asked for.
#[derive(Debug, Default)]
struct Picked {
    object: bool,
    fields: Vec<(&'static str, Field)>,
}

impl Picked {
    fn object() -> Self {
        Picked {
            object: true,
            fields: Vec::new(),
        }
    }

    fn get(&self, name: &str) -> &Field {
        const NULL: &Field = &Field::Null;
        self.fields
            .iter()
            .find(|(k, _)| *k == name)
            .map_or(NULL, |(_, f)| f)
    }

    /// A repeated key replaces the earlier value, as it does in a JSON object.
    fn set(&mut self, name: &'static str, field: Field) {
        match self.fields.iter_mut().find(|(k, _)| *k == name) {
            Some((_, f)) => *f = field,
            None => self.fields.push((name, field)),
        }
    }
}

/// Runs one picker over `value`; every picker descent goes through here so tests can count
/// them.
fn pick<T, S>(value: &T, picker: S) -> Result<S::Ok, Unreadable>
where
    T: Serialize + ?Sized,
    S: Serializer<Error = Unreadable>,
{
    #[cfg(test)]
    probe::note_pick();
    value.serialize(picker)
}

fn pick_node<T: Serialize + ?Sized>(
    value: &T,
    wanted: &'static [&'static str],
) -> Result<Picked, Unreadable> {
    pick(value, NodePick { wanted })
}

struct Walker {
    reach: PgReach,
    ctes: Vec<String>,
}

impl Walker {
    /// One key/value pair of an object: a rule key reads its node first, then the walk
    /// descends, so names land in the order the JSON walk finds them.
    fn on_key<T: Serialize + ?Sized>(&mut self, key: &str, value: &T) -> Result<(), Unreadable> {
        #[cfg(test)]
        probe::note_stack();
        if let Some(wanted) = rule(key) {
            let picked = pick_node(value, wanted)?;
            self.apply(key, &picked)?;
        }
        value.serialize(&mut *self)
    }

    /// The JSON walk's rule table; a failed guard adds nothing.
    fn apply(&mut self, key: &str, node: &Picked) -> Result<(), Unreadable> {
        let reach = &mut self.reach;
        let eq = || (String::new(), "=".to_owned());
        match key {
            "FuncCall" => reach.funcs.push(node.get("funcname").qualified()?),
            "AExpr" => {
                let (schema, name) = node.get("name").qualified()?;
                // BETWEEN is named by its keyword and compares with >= and <=.
                if name.starts_with(|c: char| c.is_ascii_alphabetic()) {
                    reach.ops.push((schema.clone(), ">=".to_owned()));
                    reach.ops.push((schema, "<=".to_owned()));
                } else {
                    reach.ops.push((schema, name));
                }
            }
            // `x IN (SELECT ...)` carries no operator name but compares with =.
            "SubLink" if node.get("oper_name").strings().is_empty() => {
                if node
                    .get("sub_link_type")
                    .is_int(SubLinkType::AnySublink as i64)
                {
                    reach.ops.push(eq());
                }
            }
            "SubLink" => reach.ops.push(node.get("oper_name").qualified()?),
            "SortBy" if !node.get("use_op").strings().is_empty() => {
                reach.ops.push(node.get("use_op").qualified()?);
            }
            // USING, NATURAL and `CASE x WHEN` compare with an = they do not name.
            "JoinExpr"
                if node.get("is_natural").is_true()
                    || node.get("using_clause").is_nonempty_list() =>
            {
                reach.ops.push(eq());
            }
            "CaseExpr" if !node.get("arg").is_null() => reach.ops.push(eq()),
            "RangeVar" => {
                let schema = node.get("schemaname").string()?;
                reach.rels.push((schema, node.get("relname").string()?));
            }
            "TypeName" | "type_name" if node.object => {
                reach.types.push(node.get("names").qualified()?);
            }
            "ColumnRef" => {
                let fields = node.get("fields").strings();
                reach.attrs.extend(fields.iter().skip(1).cloned());
            }
            "AIndirection" => reach
                .attrs
                .extend(node.get("indirection").strings().iter().cloned()),
            "CommonTableExpr" => self.ctes.push(node.get("ctename").string()?),
            _ => {}
        }
        Ok(())
    }
}

/// The scalar methods of a serializer that reads every scalar alike: each ends as `$done`,
/// 128-bit integers serde_json cannot hold fail closed, and Some and newtype structs are
/// transparent, as in `serde_json::to_value`.
macro_rules! same_scalars {
    ($done:expr) => {
        same_scalars!(@each $done; serialize_bool: bool, serialize_i8: i8, serialize_i16: i16,
            serialize_i32: i32, serialize_i64: i64, serialize_u8: u8, serialize_u16: u16,
            serialize_u32: u32, serialize_u64: u64, serialize_f32: f32, serialize_f64: f64,
            serialize_char: char, serialize_str: &str, serialize_bytes: &[u8],
            serialize_unit_struct: &'static str);
        fn serialize_i128(self, v: i128) -> Result<Self::Ok, Unreadable> {
            Field::int(v)?;
            Ok($done)
        }
        fn serialize_u128(self, v: u128) -> Result<Self::Ok, Unreadable> {
            Field::uint(v)?;
            Ok($done)
        }
        fn serialize_none(self) -> Result<Self::Ok, Unreadable> {
            Ok($done)
        }
        fn serialize_unit(self) -> Result<Self::Ok, Unreadable> {
            Ok($done)
        }
        fn serialize_unit_variant(
            self,
            _: &'static str,
            _: u32,
            _: &'static str,
        ) -> Result<Self::Ok, Unreadable> {
            Ok($done)
        }
        fn serialize_some<T: Serialize + ?Sized>(self, v: &T) -> Result<Self::Ok, Unreadable> {
            v.serialize(self)
        }
        fn serialize_newtype_struct<T: Serialize + ?Sized>(
            self,
            _: &'static str,
            v: &T,
        ) -> Result<Self::Ok, Unreadable> {
            v.serialize(self)
        }
    };
    (@each $done:expr; $($name:ident: $ty:ty),*) => {
        $(fn $name(self, _: $ty) -> Result<Self::Ok, Unreadable> {
            Ok($done)
        })*
    };
}

/// The part-by-part traits of a compound state, one body shared across the listed traits:
/// `elements` for positional parts, `fields` for named ones. `$this` binds the state,
/// `$v` the part (and `$k` its name), `$fin` the state at `end`.
macro_rules! parts {
    (elements $g:tt $ty:ty => $ok:ty; |$this:pat_param, $v:pat_param| $body:expr;
     |$fin:pat_param| $end:expr; $($tr:ident :: $m:ident),*) => {
        $(parts!(@one $g $ty => $ok; $tr; {
            fn $m<V: Serialize + ?Sized>(&mut self, $v: &V) -> Result<(), Unreadable> {
                let $this = self;
                $body
            }
            } |$fin| $end);)*
    };
    (fields $g:tt $ty:ty => $ok:ty; |$this:pat_param, $k:pat_param, $v:pat_param| $body:expr;
     |$fin:pat_param| $end:expr; $($tr:ident),*) => {
        $(parts!(@one $g $ty => $ok; $tr; {
            fn serialize_field<V: Serialize + ?Sized>(
                &mut self,
                $k: &'static str,
                $v: &V,
            ) -> Result<(), Unreadable> {
                let $this = self;
                $body
            }
            } |$fin| $end);)*
    };
    (@one [$($g:tt)*] $ty:ty => $ok:ty; $tr:ident; { $($part:tt)* } |$fin:pat_param| $end:expr) => {
        impl<$($g)*> $tr for $ty {
            type Ok = $ok;
            type Error = Unreadable;
            $($part)*
            fn end(self) -> Result<$ok, Unreadable> {
                let $fin = self;
                $end
            }
        }
    };
}

/// The walk over every value: scalars end it, lists walk each item, and objects hand each
/// key to `on_key`.
impl<'a> Serializer for &'a mut Walker {
    type Ok = ();
    type Error = Unreadable;
    type SerializeSeq = Self;
    type SerializeTuple = Self;
    type SerializeTupleStruct = Self;
    type SerializeTupleVariant = Self;
    type SerializeMap = MapWalk<'a>;
    type SerializeStruct = Self;
    type SerializeStructVariant = Self;

    same_scalars!(());
    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
        v: &T,
    ) -> Result<(), Unreadable> {
        self.on_key(variant, v)
    }
    fn serialize_seq(self, _: Option<usize>) -> Result<Self, Unreadable> {
        Ok(self)
    }
    fn serialize_tuple(self, _: usize) -> Result<Self, Unreadable> {
        Ok(self)
    }
    fn serialize_tuple_struct(self, _: &'static str, _: usize) -> Result<Self, Unreadable> {
        Ok(self)
    }
    // A rule named by a struct or tuple variant fails closed by choice: the JSON walk would
    // read every field of it as Null. No pg_query type has one.
    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
        _: usize,
    ) -> Result<Self, Unreadable> {
        if rule(variant).is_some() {
            return Err(Unreadable);
        }
        Ok(self)
    }
    fn serialize_map(self, _: Option<usize>) -> Result<MapWalk<'a>, Unreadable> {
        Ok(MapWalk {
            walker: self,
            key: None,
        })
    }
    fn serialize_struct(self, _: &'static str, _: usize) -> Result<Self, Unreadable> {
        Ok(self)
    }
    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
        _: usize,
    ) -> Result<Self, Unreadable> {
        if rule(variant).is_some() {
            return Err(Unreadable);
        }
        Ok(self)
    }
}

parts!(elements [] &mut Walker => (); |this, v| v.serialize(&mut **this); |_| Ok(());
    SerializeSeq::serialize_element, SerializeTuple::serialize_element,
    SerializeTupleStruct::serialize_field, SerializeTupleVariant::serialize_field);
parts!(fields [] &mut Walker => (); |this, key, v| this.on_key(key, v); |_| Ok(());
    SerializeStruct, SerializeStructVariant);

/// serde's default `serialize_entry` calls `serialize_key` then `serialize_value`, so the key
/// waits here. `serde_json::Value` and `BTreeMap` inputs come through this path.
struct MapWalk<'a> {
    walker: &'a mut Walker,
    key: Option<String>,
}

impl SerializeMap for MapWalk<'_> {
    type Ok = ();
    type Error = Unreadable;
    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<(), Unreadable> {
        self.key = Some(map_key(key)?);
        Ok(())
    }
    fn serialize_value<T: Serialize + ?Sized>(&mut self, v: &T) -> Result<(), Unreadable> {
        let key = self.key.take().ok_or(Unreadable)?;
        self.walker.on_key(&key, v)
    }
    fn end(self) -> Result<(), Unreadable> {
        Ok(())
    }
}

/// Reads a map key as serde_json holds it, as a string; any key that does not read as one
/// fails closed.
fn map_key<T: Serialize + ?Sized>(key: &T) -> Result<String, Unreadable> {
    match key.serialize(FieldPick)? {
        Field::Str(s) => Ok(s),
        Field::Null | Field::Bool(_) | Field::Int(_) | Field::List { .. } | Field::Other => {
            Err(Unreadable)
        }
    }
}

/// Reads a rule key's node one level deep: whether it is an object, and each wanted field
/// through `FieldPick`. Nothing else under the node is serialized.
struct NodePick {
    wanted: &'static [&'static str],
}

impl Serializer for NodePick {
    type Ok = Picked;
    type Error = Unreadable;
    type SerializeSeq = Skip<Picked>;
    type SerializeTuple = Skip<Picked>;
    type SerializeTupleStruct = Skip<Picked>;
    type SerializeTupleVariant = Skip<Picked>;
    type SerializeMap = NodeFields;
    type SerializeStruct = NodeFields;
    type SerializeStructVariant = Skip<Picked>;

    same_scalars!(Picked::default());
    // As JSON this is `{variant: v}`: an object with one key.
    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
        v: &T,
    ) -> Result<Picked, Unreadable> {
        let mut picked = Picked::object();
        if let Some(name) = self.wanted.iter().find(|w| **w == variant) {
            picked.set(name, pick(v, FieldPick)?);
        }
        Ok(picked)
    }
    fn serialize_seq(self, _: Option<usize>) -> Result<Skip<Picked>, Unreadable> {
        Ok(Skip(Picked::default()))
    }
    fn serialize_tuple(self, _: usize) -> Result<Skip<Picked>, Unreadable> {
        Ok(Skip(Picked::default()))
    }
    fn serialize_tuple_struct(self, _: &'static str, _: usize) -> Result<Skip<Picked>, Unreadable> {
        Ok(Skip(Picked::default()))
    }
    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
        _: usize,
    ) -> Result<Skip<Picked>, Unreadable> {
        self.variant(variant)
    }
    fn serialize_map(self, _: Option<usize>) -> Result<NodeFields, Unreadable> {
        Ok(self.fields())
    }
    fn serialize_struct(self, _: &'static str, _: usize) -> Result<NodeFields, Unreadable> {
        Ok(self.fields())
    }
    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
        _: usize,
    ) -> Result<Skip<Picked>, Unreadable> {
        self.variant(variant)
    }
}

impl NodePick {
    fn fields(self) -> NodeFields {
        NodeFields {
            wanted: self.wanted,
            picked: Picked::object(),
            key: None,
        }
    }

    /// A struct or tuple variant reads as `{variant: ...}`; a wanted field there would need
    /// reading inside the variant, which the walk does not mirror.
    fn variant(self, variant: &str) -> Result<Skip<Picked>, Unreadable> {
        if self.wanted.contains(&variant) {
            return Err(Unreadable);
        }
        Ok(Skip(Picked::object()))
    }
}

/// The fields of a matched object; only wanted ones are serialized, through `FieldPick`.
struct NodeFields {
    wanted: &'static [&'static str],
    picked: Picked,
    key: Option<String>,
}

impl NodeFields {
    fn take<T: Serialize + ?Sized>(&mut self, key: &str, v: &T) -> Result<(), Unreadable> {
        if let Some(name) = self.wanted.iter().find(|w| **w == key) {
            self.picked.set(name, pick(v, FieldPick)?);
        }
        Ok(())
    }
}

impl SerializeStruct for NodeFields {
    type Ok = Picked;
    type Error = Unreadable;
    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        key: &'static str,
        v: &T,
    ) -> Result<(), Unreadable> {
        self.take(key, v)
    }
    fn end(self) -> Result<Picked, Unreadable> {
        Ok(self.picked)
    }
}

impl SerializeMap for NodeFields {
    type Ok = Picked;
    type Error = Unreadable;
    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<(), Unreadable> {
        self.key = Some(map_key(key)?);
        Ok(())
    }
    fn serialize_value<T: Serialize + ?Sized>(&mut self, v: &T) -> Result<(), Unreadable> {
        let key = self.key.take().ok_or(Unreadable)?;
        self.take(&key, v)
    }
    fn end(self) -> Result<Picked, Unreadable> {
        Ok(self.picked)
    }
}

/// Reads one wanted field as `Field`. A list's items are read only along `NAME_PATH` and
/// objects are never opened, so a pick stays shallow however nested the value is.
struct FieldPick;

impl Serializer for FieldPick {
    type Ok = Field;
    type Error = Unreadable;
    type SerializeSeq = Names;
    type SerializeTuple = Names;
    type SerializeTupleStruct = Names;
    type SerializeTupleVariant = Skip<Field>;
    type SerializeMap = Skip<Field>;
    type SerializeStruct = Skip<Field>;
    type SerializeStructVariant = Skip<Field>;

    fn serialize_bool(self, v: bool) -> Result<Field, Unreadable> {
        Ok(Field::Bool(v))
    }
    fn serialize_i8(self, v: i8) -> Result<Field, Unreadable> {
        Ok(Field::Int(v.into()))
    }
    fn serialize_i16(self, v: i16) -> Result<Field, Unreadable> {
        Ok(Field::Int(v.into()))
    }
    fn serialize_i32(self, v: i32) -> Result<Field, Unreadable> {
        Ok(Field::Int(v.into()))
    }
    fn serialize_i64(self, v: i64) -> Result<Field, Unreadable> {
        Ok(Field::Int(v))
    }
    fn serialize_i128(self, v: i128) -> Result<Field, Unreadable> {
        Field::int(v)
    }
    fn serialize_u8(self, v: u8) -> Result<Field, Unreadable> {
        Ok(Field::Int(v.into()))
    }
    fn serialize_u16(self, v: u16) -> Result<Field, Unreadable> {
        Ok(Field::Int(v.into()))
    }
    fn serialize_u32(self, v: u32) -> Result<Field, Unreadable> {
        Ok(Field::Int(v.into()))
    }
    fn serialize_u64(self, v: u64) -> Result<Field, Unreadable> {
        Field::int(v.into())
    }
    fn serialize_u128(self, v: u128) -> Result<Field, Unreadable> {
        Field::uint(v)
    }
    fn serialize_f32(self, v: f32) -> Result<Field, Unreadable> {
        Ok(Field::float(v.into()))
    }
    fn serialize_f64(self, v: f64) -> Result<Field, Unreadable> {
        Ok(Field::float(v))
    }
    fn serialize_char(self, v: char) -> Result<Field, Unreadable> {
        Ok(Field::Str(v.to_string()))
    }
    fn serialize_str(self, v: &str) -> Result<Field, Unreadable> {
        Ok(Field::Str(v.to_owned()))
    }
    // serde_json holds bytes as a list of numbers, none of them a name.
    fn serialize_bytes(self, v: &[u8]) -> Result<Field, Unreadable> {
        Ok(Field::List {
            len: v.len(),
            strings: Vec::new(),
        })
    }
    fn serialize_none(self) -> Result<Field, Unreadable> {
        Ok(Field::Null)
    }
    fn serialize_some<T: Serialize + ?Sized>(self, v: &T) -> Result<Field, Unreadable> {
        v.serialize(self)
    }
    fn serialize_unit(self) -> Result<Field, Unreadable> {
        Ok(Field::Null)
    }
    fn serialize_unit_struct(self, _: &'static str) -> Result<Field, Unreadable> {
        Ok(Field::Null)
    }
    fn serialize_unit_variant(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
    ) -> Result<Field, Unreadable> {
        Ok(Field::Str(variant.to_owned()))
    }
    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        v: &T,
    ) -> Result<Field, Unreadable> {
        v.serialize(self)
    }
    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: &T,
    ) -> Result<Field, Unreadable> {
        Ok(Field::Other)
    }
    fn serialize_seq(self, _: Option<usize>) -> Result<Names, Unreadable> {
        Ok(Names::default())
    }
    fn serialize_tuple(self, _: usize) -> Result<Names, Unreadable> {
        Ok(Names::default())
    }
    fn serialize_tuple_struct(self, _: &'static str, _: usize) -> Result<Names, Unreadable> {
        Ok(Names::default())
    }
    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Skip<Field>, Unreadable> {
        Ok(Skip(Field::Other))
    }
    fn serialize_map(self, _: Option<usize>) -> Result<Skip<Field>, Unreadable> {
        Ok(Skip(Field::Other))
    }
    fn serialize_struct(self, _: &'static str, _: usize) -> Result<Skip<Field>, Unreadable> {
        Ok(Skip(Field::Other))
    }
    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Skip<Field>, Unreadable> {
        Ok(Skip(Field::Other))
    }
}

/// Where a list item holds its name: an item names something only as
/// `{node: {String: {sval: <str>}}}`.
const NAME_PATH: [&str; 3] = ["node", "String", "sval"];

/// A list read by `FieldPick`: its length, and the items that read as names.
#[derive(Default)]
struct Names {
    len: usize,
    strings: Vec<String>,
}

parts!(elements [] Names => Field; |this, v| {
        this.len += 1;
        this.strings.extend(pick(v, PathPick { path: &NAME_PATH })?);
        Ok(())
    };
    |this| Ok(Field::List { len: this.len, strings: this.strings });
    SerializeSeq::serialize_element, SerializeTuple::serialize_element,
    SerializeTupleStruct::serialize_field);

/// Reads the string at `path` inside a value, as `value[p0][p1]...as_str()` does on its JSON
/// copy. Only the entry or variant on the path is serialized, so a non-matching variant's
/// payload is never walked and nested lists of names stay linear.
struct PathPick {
    path: &'static [&'static str],
}

impl PathPick {
    /// A struct or tuple variant reads as `{variant: ...}`; one on the path would need reading
    /// inside it, which the walk does not mirror.
    fn variant(self, variant: &str) -> Result<Skip<Option<String>>, Unreadable> {
        if self.path.first() == Some(&variant) {
            return Err(Unreadable);
        }
        Ok(Skip(None))
    }

    fn fields(self) -> PathFields {
        PathFields {
            path: self.path,
            found: None,
            key: None,
        }
    }
}

impl Serializer for PathPick {
    type Ok = Option<String>;
    type Error = Unreadable;
    type SerializeSeq = Skip<Option<String>>;
    type SerializeTuple = Skip<Option<String>>;
    type SerializeTupleStruct = Skip<Option<String>>;
    type SerializeTupleVariant = Skip<Option<String>>;
    type SerializeMap = PathFields;
    type SerializeStruct = PathFields;
    type SerializeStructVariant = Skip<Option<String>>;

    same_scalars!(@each None; serialize_bool: bool, serialize_i8: i8, serialize_i16: i16,
        serialize_i32: i32, serialize_i64: i64, serialize_u8: u8, serialize_u16: u16,
        serialize_u32: u32, serialize_u64: u64, serialize_f32: f32, serialize_f64: f64,
        serialize_bytes: &[u8], serialize_unit_struct: &'static str);
    fn serialize_i128(self, v: i128) -> Result<Option<String>, Unreadable> {
        Field::int(v)?;
        Ok(None)
    }
    fn serialize_u128(self, v: u128) -> Result<Option<String>, Unreadable> {
        Field::uint(v)?;
        Ok(None)
    }
    fn serialize_char(self, v: char) -> Result<Option<String>, Unreadable> {
        Ok(self.path.is_empty().then(|| v.to_string()))
    }
    fn serialize_str(self, v: &str) -> Result<Option<String>, Unreadable> {
        Ok(self.path.is_empty().then(|| v.to_owned()))
    }
    fn serialize_none(self) -> Result<Option<String>, Unreadable> {
        Ok(None)
    }
    fn serialize_unit(self) -> Result<Option<String>, Unreadable> {
        Ok(None)
    }
    // serde_json holds a unit variant as its name, a string.
    fn serialize_unit_variant(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
    ) -> Result<Option<String>, Unreadable> {
        Ok(self.path.is_empty().then(|| variant.to_owned()))
    }
    fn serialize_some<T: Serialize + ?Sized>(self, v: &T) -> Result<Option<String>, Unreadable> {
        v.serialize(self)
    }
    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        v: &T,
    ) -> Result<Option<String>, Unreadable> {
        v.serialize(self)
    }
    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
        v: &T,
    ) -> Result<Option<String>, Unreadable> {
        match self.path.split_first() {
            Some((head, rest)) if *head == variant => pick(v, PathPick { path: rest }),
            _ => Ok(None),
        }
    }
    fn serialize_seq(self, _: Option<usize>) -> Result<Skip<Option<String>>, Unreadable> {
        Ok(Skip(None))
    }
    fn serialize_tuple(self, _: usize) -> Result<Skip<Option<String>>, Unreadable> {
        Ok(Skip(None))
    }
    fn serialize_tuple_struct(
        self,
        _: &'static str,
        _: usize,
    ) -> Result<Skip<Option<String>>, Unreadable> {
        Ok(Skip(None))
    }
    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
        _: usize,
    ) -> Result<Skip<Option<String>>, Unreadable> {
        self.variant(variant)
    }
    fn serialize_map(self, _: Option<usize>) -> Result<PathFields, Unreadable> {
        Ok(self.fields())
    }
    fn serialize_struct(self, _: &'static str, _: usize) -> Result<PathFields, Unreadable> {
        Ok(self.fields())
    }
    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
        _: usize,
    ) -> Result<Skip<Option<String>>, Unreadable> {
        self.variant(variant)
    }
}

/// The entries of an object on a path; only the one keyed by the path's head is serialized,
/// and a repeated key replaces the earlier find, as in a JSON object.
struct PathFields {
    path: &'static [&'static str],
    found: Option<String>,
    key: Option<String>,
}

impl PathFields {
    fn take<T: Serialize + ?Sized>(&mut self, key: &str, v: &T) -> Result<(), Unreadable> {
        if let Some((head, rest)) = self.path.split_first()
            && *head == key
        {
            self.found = pick(v, PathPick { path: rest })?;
        }
        Ok(())
    }
}

impl SerializeStruct for PathFields {
    type Ok = Option<String>;
    type Error = Unreadable;
    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        key: &'static str,
        v: &T,
    ) -> Result<(), Unreadable> {
        self.take(key, v)
    }
    fn end(self) -> Result<Option<String>, Unreadable> {
        Ok(self.found)
    }
}

impl SerializeMap for PathFields {
    type Ok = Option<String>;
    type Error = Unreadable;
    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<(), Unreadable> {
        self.key = Some(map_key(key)?);
        Ok(())
    }
    fn serialize_value<T: Serialize + ?Sized>(&mut self, v: &T) -> Result<(), Unreadable> {
        let key = self.key.take().ok_or(Unreadable)?;
        self.take(&key, v)
    }
    fn end(self) -> Result<Option<String>, Unreadable> {
        Ok(self.found)
    }
}

/// A compound value a picker does not open: its parts are never serialized, and it ends as
/// the value fixed when it began.
struct Skip<T>(T);

parts!(elements [T] Skip<T> => T; |_, _| Ok(()); |this| Ok(this.0);
    SerializeSeq::serialize_element, SerializeTuple::serialize_element,
    SerializeTupleStruct::serialize_field, SerializeTupleVariant::serialize_field);
parts!(fields [T] Skip<T> => T; |_, _, _| Ok(()); |this| Ok(this.0);
    SerializeStruct, SerializeStructVariant);

impl<T> SerializeMap for Skip<T> {
    type Ok = T;
    type Error = Unreadable;
    fn serialize_key<V: Serialize + ?Sized>(&mut self, _: &V) -> Result<(), Unreadable> {
        Ok(())
    }
    fn serialize_value<V: Serialize + ?Sized>(&mut self, _: &V) -> Result<(), Unreadable> {
        Ok(())
    }
    fn end(self) -> Result<T, Unreadable> {
        Ok(self.0)
    }
}

/// Test-only measurements of the walk on this thread: the deepest stack it reached and how
/// many picker descents it made.
#[cfg(test)]
pub(super) mod probe {
    use std::cell::Cell;

    thread_local! {
        static LOWEST: Cell<usize> = const { Cell::new(usize::MAX) };
        static PICKS: Cell<u64> = const { Cell::new(0) };
    }

    pub(crate) fn reset() {
        LOWEST.set(usize::MAX);
        PICKS.set(0);
    }

    /// Keeps the lowest stack address seen so far; the stack grows down.
    #[inline(never)]
    pub(crate) fn note_stack() {
        let marker = 0u8;
        let addr = std::ptr::from_ref(std::hint::black_box(&marker)).addr();
        LOWEST.set(LOWEST.get().min(addr));
    }

    pub(crate) fn lowest() -> usize {
        LOWEST.get()
    }

    pub(crate) fn note_pick() {
        PICKS.set(PICKS.get() + 1);
    }

    pub(crate) fn picks() -> u64 {
        PICKS.get()
    }
}
