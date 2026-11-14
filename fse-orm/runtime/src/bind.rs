//! Type-checked binds for the checked query macros.
//!
//! sqlx verifies a `query!`'s SQL and result columns against the live
//! database, but SQLite only reports how many parameters a statement has,
//! never their types — so sqlx accepts *any* encodable value for a `?`.
//! `update!(Donation, db, id == 1; fixed_amount = some_string)` would
//! compile, store TEXT in a REAL column, and every later read of that row
//! would fail to decode. The macros therefore never hand a value to sqlx
//! as written: every `insert!`/`update!` assignment and every `find!`-family
//! filter value goes through [`IntoColumn`] into the struct field's own
//! Rust type first. A value of the wrong type is a compile error at the
//! value, and what is bound is always exactly what the struct would hold.
//!
//! The field type is never spelled by the macro (it can't be — a type may
//! not be imported at the call site): the generated code passes an
//! accessor closure, `|r: &Product| &r.price`, and the field type is
//! inferred from it.

use std::borrow::Cow;

/// A value that may be stored in, or compared with, a column whose struct
/// field has the Rust type `T`.
///
/// Implemented for:
/// - `T` itself, and `&T` for `T: Clone`;
/// - `T` where the field is `Option<T>` (stored as `Some`);
/// - `&str`, `&&str`, `&String`, `Box<str>`, `Cow<str>` for `String` and
///   `Option<String>`, and `Option<&str>`/`Option<&String>` for
///   `Option<String>`;
/// - `&[u8]` for `Vec<u8>` and `Option<Vec<u8>>`;
/// - lossless widenings: `i8`..`i32`/`u8`..`u32` for `i64`, and those plus
///   `f32` for `f64` (so an integer literal fills a REAL column), also
///   where the field is an `Option` of either.
///
/// Nothing else: a `String` for an `f64` column, an `Option<_>` for a NOT
/// NULL column, an `i64` for an `f64` column (lossy) or a `&str` for a
/// `NaiveDateTime` column is rejected at compile time. Implement it for
/// your own types if a column should accept them.
///
/// What `update!(Donation, db, id == 1; fixed_amount = v)` expands to,
/// for a field `fixed_amount: Option<f64>`:
///
/// ```
/// use fse_orm::__private::column_value;
/// struct Donation { fixed_amount: Option<f64>, comment: Option<String> }
///
/// let v: Option<f64> = column_value(|r: &Donation| &r.fixed_amount, 12.5);
/// assert_eq!(v, Some(12.5));
/// let v = column_value(|r: &Donation| &r.fixed_amount, 12); // integer literal
/// assert_eq!(v, Some(12.0));
/// let v = column_value(|r: &Donation| &r.comment, "thanks");
/// assert_eq!(v.as_deref(), Some("thanks"));
/// ```
///
/// A string for a REAL column does not compile:
///
/// ```compile_fail,E0277
/// # use fse_orm::__private::column_value;
/// # struct Donation { fixed_amount: Option<f64> }
/// let v = column_value(|r: &Donation| &r.fixed_amount, String::from("12.50"));
/// ```
///
/// Nor does an `Option` for a NOT NULL column, or a lossy `i64` for `f64`:
///
/// ```compile_fail,E0277
/// # use fse_orm::__private::column_value;
/// # struct Product { name: String }
/// let v = column_value(|r: &Product| &r.name, Some(String::from("Mug")));
/// ```
///
/// ```compile_fail,E0277
/// # use fse_orm::__private::column_value;
/// # struct Product { price: f64 }
/// let cents: i64 = 1250;
/// let v = column_value(|r: &Product| &r.price, cents);
/// ```
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a valid value for a column of Rust type `{T}`",
    label = "expected `{T}` (the struct field's type) here",
    note = "the checked query macros bind every value as the field's own type: pass a `{T}`, or convert this value first"
)]
pub trait IntoColumn<T> {
    fn into_column(self) -> T;
}

impl<T> IntoColumn<T> for T {
    fn into_column(self) -> T {
        self
    }
}

impl<T> IntoColumn<Option<T>> for T {
    fn into_column(self) -> Option<T> {
        Some(self)
    }
}

impl<T: Clone> IntoColumn<T> for &T {
    fn into_column(self) -> T {
        self.clone()
    }
}

macro_rules! text_sources {
    ($($src:ty => |$v:ident| $conv:expr;)*) => {$(
        impl IntoColumn<String> for $src {
            fn into_column(self) -> String {
                let $v = self;
                $conv
            }
        }
        impl IntoColumn<Option<String>> for $src {
            fn into_column(self) -> Option<String> {
                let $v = self;
                Some($conv)
            }
        }
    )*};
}

text_sources! {
    &str => |v| v.to_owned();
    &&str => |v| (*v).to_owned();
    Box<str> => |v| v.into_string();
    Cow<'_, str> => |v| v.into_owned();
}

// `&String` → `String` is the generic `&T` impl above.
impl IntoColumn<Option<String>> for &String {
    fn into_column(self) -> Option<String> {
        Some(self.clone())
    }
}

impl IntoColumn<Option<String>> for Option<&str> {
    fn into_column(self) -> Option<String> {
        self.map(str::to_owned)
    }
}

impl IntoColumn<Option<String>> for Option<&String> {
    fn into_column(self) -> Option<String> {
        self.cloned()
    }
}

impl IntoColumn<Vec<u8>> for &[u8] {
    fn into_column(self) -> Vec<u8> {
        self.to_vec()
    }
}

impl IntoColumn<Option<Vec<u8>>> for &[u8] {
    fn into_column(self) -> Option<Vec<u8>> {
        Some(self.to_vec())
    }
}

macro_rules! widen {
    ($target:ty: $($src:ty),*) => {$(
        impl IntoColumn<$target> for $src {
            fn into_column(self) -> $target {
                <$target>::from(self)
            }
        }
        impl IntoColumn<Option<$target>> for $src {
            fn into_column(self) -> Option<$target> {
                Some(<$target>::from(self))
            }
        }
    )*};
}

widen!(i64: i8, i16, i32, u8, u16, u32);
widen!(f64: f32, i8, i16, i32, u8, u16, u32);

/// Hidden helpers the macros expand to. Each takes an accessor closure
/// (`|r: &Table| &r.field`) only to infer the field's type; it is never
/// called.
#[doc(hidden)]
pub mod __private {
    use super::IntoColumn;

    /// A value for the field itself (`insert!`/`update!`, filters on a NOT
    /// NULL column, `_opt` filters on a nullable one).
    pub fn column_value<S, F, V: IntoColumn<F>>(_field: impl FnOnce(&S) -> &F, value: V) -> F {
        value.into_column()
    }

    /// A value for what a nullable field holds when set: the `x` of
    /// `Some(x)`, or a comparison operand on a nullable column.
    pub fn column_inner_value<S, T, V: IntoColumn<T>>(
        _field: impl FnOnce(&S) -> &Option<T>,
        value: V,
    ) -> T {
        value.into_column()
    }

    /// A literal `None` for a nullable field — spelled out because
    /// `Option<String>` accepts several `Option` types, so a bare `None`
    /// alone would leave its type ambiguous.
    pub fn column_none<S, T>(_field: impl FnOnce(&S) -> &Option<T>) -> Option<T> {
        None
    }

    /// An `_opt` filter operand on a NOT NULL column: `None` means "no
    /// filter", `Some(x)` compares.
    pub fn column_opt_value<S, T, V: IntoColumn<Option<T>>>(
        _field: impl FnOnce(&S) -> &T,
        value: V,
    ) -> Option<T> {
        value.into_column()
    }

    /// A literal `None` as an `_opt` filter operand on a NOT NULL column.
    pub fn column_opt_none<S, T>(_field: impl FnOnce(&S) -> &T) -> Option<T> {
        None
    }
}
