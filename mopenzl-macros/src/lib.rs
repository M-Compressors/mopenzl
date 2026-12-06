//! The `#[columns]` attribute of mopenzl's columnar `serde` format.
//!
//! Use it through `mopenzl::framing::serde::columns` with mopenzl's `serde`
//! feature: the attribute expands to paths inside `mopenzl`, and its
//! documentation and examples live there.

use proc_macro::TokenStream;

mod core;

/// Gives fields of a `serde` type a number or a codec in mopenzl's columnar
/// format; place it above `#[derive(Serialize, Deserialize)]`.
///
/// `#[column(id = N)]` stores a named field by number instead of by name,
/// and `#[column(codec = "graph")]` compresses the columns of the field's
/// values with the compressor's graph of that name. Other serializers see
/// the type as before. See `mopenzl::framing::serde::columns`.
#[proc_macro_attribute]
pub fn columns(attr: TokenStream, item: TokenStream) -> TokenStream {
    core::expand(attr.into(), item.into())
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}
