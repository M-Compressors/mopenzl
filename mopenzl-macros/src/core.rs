//! The expansion of `#[columns]`.
//!
//! A marked field keeps its type. Its `Serialize` side goes through a
//! generated function that wraps the value in a newtype whose name carries
//! the marker: the columnar encoder reads the field's number and codec from
//! it, and every other serializer sees the newtype as its value. A numbered
//! field also gets the alias `#N`, the key the columnar decoder reads it by.
//!
//! A field with its own serializer (`with`, `serialize_with`) is serialized
//! through a wrapper type declared next to the item, generic over the item's
//! parameters the field's type mentions and bounded by the predicates that
//! mention only those.

use proc_macro2::{Span, TokenStream, TokenTree};
use quote::{ToTokens, format_ident, quote};
use syn::ext::IdentExt;
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::{
    Attribute, Data, DeriveInput, Expr, ExprLit, Fields, GenericParam, Generics, Ident, Lit,
    LitInt, LitStr, Meta, Path, Token, Type, WhereClause, WherePredicate, parse_quote,
};

/// The newtype-name prefix the encoder reads markers from; `MARKER` in
/// `mopenzl::framing::serde::core`.
const MARKER: &str = "\0mopenzl:";

/// What `#[column(...)]` asks of one field.
#[derive(Debug, Default)]
struct Column {
    id: Option<(u32, Span)>,
    codec: Option<String>,
}

impl Column {
    /// The newtype name the encoder reads: [`MARKER`], then `id=N;` and
    /// `codec=NAME`, each when given.
    fn marker(&self) -> String {
        let mut marker = String::from(MARKER);
        if let Some((id, _)) = self.id {
            marker.push_str(&format!("id={id}"));
            if self.codec.is_some() {
                marker.push(';');
            }
        }
        if let Some(codec) = &self.codec {
            marker.push_str("codec=");
            marker.push_str(codec);
        }
        marker
    }
}

/// What the expansion needs to know about the item.
struct Item {
    /// The path of the `mopenzl` crate.
    krate: Path,
    /// The item's name, for generated wrapper types.
    name: String,
    /// Whether the item derives `Serialize`; without it no function is
    /// generated, and numbered fields only get their alias.
    serializes: bool,
    /// The item's generic parameters and where clause.
    generics: Generics,
    /// The serializing bounds of the item's `#[serde(bound)]`.
    bounds: Vec<WherePredicate>,
}

/// A field's own serialization, taken out of its `#[serde]` attributes.
#[derive(Default)]
struct Own {
    /// The function its `with` or `serialize_with` names.
    function: Option<TokenStream>,
    /// The serializing bounds of its `#[serde(bound)]`, if it has one.
    bounds: Option<Vec<WherePredicate>>,
}

/// Expands `#[columns(attr)] item`.
///
/// # Errors
///
/// An argument other than `crate = "path"`, an item that is not a struct or
/// enum, or a `#[column]` the format cannot honor.
pub(crate) fn expand(attr: TokenStream, item: TokenStream) -> syn::Result<TokenStream> {
    let krate = crate_path(attr)?;
    let mut input: DeriveInput = syn::parse2(item)?;
    let cx = Item {
        krate,
        name: input.ident.unraw().to_string(),
        serializes: derives_serialize(&input.attrs)?,
        generics: input.generics.clone(),
        bounds: container_bounds(&input.attrs)?,
    };
    let base = snake(&input.ident.unraw().to_string());
    let mut helpers = Vec::new();
    match &mut input.data {
        Data::Struct(data) => mark_fields(&mut data.fields, &base, &cx, &mut helpers)?,
        Data::Enum(data) => {
            for variant in &mut data.variants {
                mark_fields(&mut variant.fields, &base, &cx, &mut helpers)?;
            }
        }
        Data::Union(data) => {
            return Err(syn::Error::new(
                data.union_token.span(),
                "#[columns] supports structs and enums",
            ));
        }
    }
    Ok(quote! {
        #input
        #(#helpers)*
    })
}

/// The `crate = "path"` argument, or `::mopenzl`.
fn crate_path(attr: TokenStream) -> syn::Result<Path> {
    let mut krate: Path = parse_quote!(::mopenzl);
    let parser = syn::meta::parser(|meta| {
        if meta.path.is_ident("crate") {
            let path: LitStr = meta.value()?.parse()?;
            krate = path.parse()?;
            Ok(())
        } else {
            Err(meta.error("expected `crate = \"path\"`"))
        }
    });
    syn::parse::Parser::parse2(parser, attr)?;
    Ok(krate)
}

/// Whether a `#[derive]` of the item names `Serialize`.
fn derives_serialize(attrs: &[Attribute]) -> syn::Result<bool> {
    for attr in attrs.iter().filter(|attr| attr.path().is_ident("derive")) {
        let paths = attr.parse_args_with(Punctuated::<Path, Token![,]>::parse_terminated)?;
        if paths.iter().any(|path| {
            path.segments
                .last()
                .is_some_and(|segment| segment.ident == "Serialize")
        }) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The serializing predicates of an item's `#[serde(bound)]`.
fn container_bounds(attrs: &[Attribute]) -> syn::Result<Vec<WherePredicate>> {
    let mut bounds = Vec::new();
    for attr in attrs.iter().filter(|attr| attr.path().is_ident("serde")) {
        let metas = attr.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)?;
        for meta in metas.iter().filter(|meta| meta.path().is_ident("bound")) {
            bounds.extend(serialize_bound(meta)?.unwrap_or_default());
        }
    }
    Ok(bounds)
}

/// The predicates `bound = "..."` or `bound(serialize = "...")` gives the
/// `Serialize` impl; `None` when it gives only deserializing ones.
fn serialize_bound(meta: &Meta) -> syn::Result<Option<Vec<WherePredicate>>> {
    let text = match meta {
        Meta::NameValue(_) => Some(string_value(meta)?),
        Meta::List(list) => {
            let mut text = None;
            list.parse_nested_meta(|nested| {
                let value: LitStr = nested.value()?.parse()?;
                if nested.path.is_ident("serialize") {
                    text = Some(value.value());
                }
                Ok(())
            })?;
            text
        }
        Meta::Path(path) => return Err(syn::Error::new(path.span(), "expected a bound")),
    };
    text.map(|text| {
        let clause: WhereClause = syn::parse_str(&format!("where {text}"))?;
        Ok(clause.predicates.into_iter().collect())
    })
    .transpose()
}

/// The identifiers and lifetimes (as `'name`) `tokens` mention.
fn mentions(tokens: TokenStream, out: &mut Vec<String>) {
    let mut lifetime = false;
    for token in tokens {
        match token {
            TokenTree::Group(group) => mentions(group.stream(), out),
            TokenTree::Ident(ident) if lifetime => out.push(format!("'{ident}")),
            TokenTree::Ident(ident) => out.push(ident.to_string()),
            TokenTree::Punct(punct) => {
                lifetime = punct.as_char() == '\'';
                continue;
            }
            TokenTree::Literal(_) => {}
        }
        lifetime = false;
    }
}

/// The name a generic parameter is mentioned by.
fn param_name(param: &GenericParam) -> String {
    match param {
        GenericParam::Lifetime(param) => format!("'{}", param.lifetime.ident),
        GenericParam::Type(param) => param.ident.to_string(),
        GenericParam::Const(param) => param.ident.to_string(),
    }
}

/// The part of the item's generics a wrapper around a field of type `ty`
/// needs: the parameters `ty` mentions, without defaults, and the
/// predicates (inline, where clause, item and field `#[serde(bound)]`) that
/// mention some of those and no other parameter.
fn wrapper_generics(
    generics: &Generics,
    ty: &Type,
    extra: &[WherePredicate],
) -> (Vec<GenericParam>, Vec<WherePredicate>) {
    let all: Vec<String> = generics.params.iter().map(param_name).collect();
    let mut in_type = Vec::new();
    mentions(ty.to_token_stream(), &mut in_type);
    let used: Vec<String> = all
        .iter()
        .filter(|name| in_type.contains(name))
        .cloned()
        .collect();
    // Whether `tokens` mention a used parameter and no unused one.
    let fits = |tokens: TokenStream| {
        let mut names = Vec::new();
        mentions(tokens, &mut names);
        let params: Vec<&String> = names.iter().filter(|name| all.contains(name)).collect();
        !params.is_empty() && params.iter().all(|name| used.contains(name))
    };
    let mut params = Vec::new();
    let mut predicates = Vec::new();
    for param in &generics.params {
        if !used.contains(&param_name(param)) {
            continue;
        }
        let mut param = param.clone();
        match &mut param {
            GenericParam::Lifetime(lifetime) => {
                lifetime.colon_token = None;
                lifetime.bounds.clear();
            }
            GenericParam::Type(ty) => {
                ty.default = None;
                let ident = &ty.ident;
                for bound in core::mem::take(&mut ty.bounds) {
                    let predicate: WherePredicate = parse_quote!(#ident: #bound);
                    if fits(predicate.to_token_stream()) {
                        predicates.push(predicate);
                    }
                }
                ty.colon_token = None;
            }
            GenericParam::Const(constant) => {
                constant.default = None;
            }
        }
        params.push(param);
    }
    let clause = generics
        .where_clause
        .iter()
        .flat_map(|clause| &clause.predicates);
    for predicate in clause.chain(extra) {
        if fits(predicate.to_token_stream()) {
            predicates.push(predicate.clone());
        }
    }
    (params, predicates)
}

/// `CamelCase` as `camel_case`, for generated function names.
fn snake(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    for (index, c) in name.chars().enumerate() {
        if c.is_uppercase() && index > 0 && !out.ends_with('_') {
            out.push('_');
        }
        out.extend(c.to_lowercase());
    }
    out
}

/// Applies the `#[column]` attributes of one struct's or variant's fields.
/// Helper functions are named after the item (`base`) and numbered in the
/// order of `helpers`.
fn mark_fields(
    fields: &mut Fields,
    base: &str,
    cx: &Item,
    helpers: &mut Vec<TokenStream>,
) -> syn::Result<()> {
    let mut ids: Vec<u32> = Vec::new();
    for field in fields.iter_mut() {
        let Some(column) = take_column(&mut field.attrs)? else {
            continue;
        };
        if let Some((id, span)) = column.id {
            if field.ident.is_none() {
                return Err(syn::Error::new(
                    span,
                    "a tuple field has no name to replace with a number",
                ));
            }
            if ids.contains(&id) {
                return Err(syn::Error::new(
                    span,
                    format!("field number {id} is used twice"),
                ));
            }
            ids.push(id);
            let alias = format!("#{id}");
            field.attrs.push(parse_quote!(#[serde(alias = #alias)]));
        }
        let own = take_serializer(&mut field.attrs)?;
        if !cx.serializes {
            continue;
        }
        let index = helpers.len();
        let name = format_ident!("__mopenzl_columns_{}_{}", base, index);
        helpers.push(helper(&name, index, &column.marker(), &own, &field.ty, cx));
        let path = name.to_string();
        field
            .attrs
            .push(parse_quote!(#[serde(serialize_with = #path)]));
        // serde infers no bound for a `serialize_with` field; the plain
        // helper needs the field to be `Serialize`, unless the field states
        // its own bounds.
        if own.function.is_none() && own.bounds.is_none() && !cx.generics.params.is_empty() {
            let ty = &field.ty;
            let krate = &cx.krate;
            let bound = quote!(#ty: #krate::framing::serde::__private::Serialize).to_string();
            field
                .attrs
                .push(parse_quote!(#[serde(bound(serialize = #bound))]));
        }
    }
    Ok(())
}

/// Removes a field's `#[column(...)]` attributes and returns what they ask.
fn take_column(attrs: &mut Vec<Attribute>) -> syn::Result<Option<Column>> {
    let mut column: Option<Column> = None;
    let mut error = None;
    attrs.retain(|attr| {
        if !attr.path().is_ident("column") {
            return true;
        }
        let found = column.get_or_insert_with(Column::default);
        let parsed = attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("id") {
                let lit: LitInt = meta.value()?.parse()?;
                if found
                    .id
                    .replace((lit.base10_parse()?, lit.span()))
                    .is_some()
                {
                    return Err(meta.error("`id` is given twice"));
                }
                Ok(())
            } else if meta.path.is_ident("codec") {
                let lit: LitStr = meta.value()?.parse()?;
                if lit.value().is_empty() {
                    return Err(syn::Error::new(lit.span(), "a codec needs a graph name"));
                }
                if found.codec.replace(lit.value()).is_some() {
                    return Err(meta.error("`codec` is given twice"));
                }
                Ok(())
            } else {
                Err(meta.error("expected `id = N` or `codec = \"graph\"`"))
            }
        });
        if let Err(parsed) = parsed {
            error.get_or_insert(parsed);
        } else if found.id.is_none() && found.codec.is_none() {
            error.get_or_insert(syn::Error::new(
                attr.span(),
                "expected `id = N` or `codec = \"graph\"`",
            ));
        }
        false
    });
    match error {
        Some(error) => Err(error),
        None => Ok(column),
    }
}

/// Takes the field's own `with` or `serialize_with` out of its `#[serde]`
/// attributes, keeping `with`'s deserializer, and returns the serializing
/// function and the field's serializing bounds.
///
/// # Errors
///
/// A field serde skips or flattens, or a malformed `#[serde]` attribute.
fn take_serializer(attrs: &mut Vec<Attribute>) -> syn::Result<Own> {
    let mut own = Own::default();
    for attr in attrs
        .iter_mut()
        .filter(|attr| attr.path().is_ident("serde"))
    {
        let metas = attr.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)?;
        let mut kept: Punctuated<Meta, Token![,]> = Punctuated::new();
        for meta in metas {
            let path = meta.path();
            if ["skip", "skip_serializing", "flatten"]
                .iter()
                .any(|name| path.is_ident(name))
            {
                return Err(syn::Error::new(
                    meta.span(),
                    "#[column] cannot mark a field serde skips or flattens",
                ));
            }
            if path.is_ident("with") {
                let module = string_value(&meta)?;
                let function: Path = syn::parse_str(&module)?;
                own.function = Some(quote!(#function::serialize));
                let deserialize = format!("{module}::deserialize");
                kept.push(parse_quote!(deserialize_with = #deserialize));
            } else if path.is_ident("serialize_with") {
                let function: Path = syn::parse_str(&string_value(&meta)?)?;
                own.function = Some(function.into_token_stream());
            } else {
                if path.is_ident("bound")
                    && let Some(bounds) = serialize_bound(&meta)?
                {
                    own.bounds.get_or_insert_with(Vec::new).extend(bounds);
                }
                kept.push(meta);
            }
        }
        *attr = parse_quote!(#[serde(#kept)]);
    }
    attrs.retain(|attr| {
        !attr.path().is_ident("serde")
            || !matches!(&attr.meta, Meta::List(list) if list.tokens.is_empty())
    });
    Ok(own)
}

/// The string of a `name = "value"` serde argument.
fn string_value(meta: &Meta) -> syn::Result<String> {
    match meta {
        Meta::NameValue(pair) => match &pair.value {
            Expr::Lit(ExprLit {
                lit: Lit::Str(value),
                ..
            }) => Ok(value.value()),
            other => Err(syn::Error::new(other.span(), "expected a string")),
        },
        other => Err(syn::Error::new(other.span(), "expected `name = \"value\"`")),
    }
}

/// The `serialize_with` function of a marked field: the value, through the
/// field's own serializer if it has one, inside the marker newtype.
fn helper(
    name: &Ident,
    index: usize,
    marker: &str,
    own: &Own,
    ty: &Type,
    cx: &Item,
) -> TokenStream {
    let krate = &cx.krate;
    let private = quote!(#krate::framing::serde::__private);
    let marker = LitStr::new(marker, Span::call_site());
    let Some(function) = &own.function else {
        return quote! {
            #[doc(hidden)]
            fn #name<__V, __S>(
                value: &__V,
                serializer: __S,
            ) -> ::core::result::Result<
                <__S as #private::Serializer>::Ok,
                <__S as #private::Serializer>::Error,
            >
            where
                __V: ?::core::marker::Sized + #private::Serialize,
                __S: #private::Serializer,
            {
                #private::column(#marker, value, serializer)
            }
        };
    };
    let mut extra = cx.bounds.clone();
    extra.extend(own.bounds.iter().flatten().cloned());
    let (params, predicates) = wrapper_generics(&cx.generics, ty, &extra);
    let args: Vec<TokenStream> = params
        .iter()
        .map(|param| match param {
            GenericParam::Lifetime(param) => param.lifetime.to_token_stream(),
            GenericParam::Type(param) => param.ident.to_token_stream(),
            GenericParam::Const(param) => param.ident.to_token_stream(),
        })
        .collect();
    let clause = if predicates.is_empty() {
        quote!()
    } else {
        quote!(where #(#predicates,)*)
    };
    let wrapper = format_ident!("__MopenzlColumns{}{}", cx.name, index);
    quote! {
        #[doc(hidden)]
        struct #wrapper<'__a, #(#params),*>(&'__a #ty) #clause;

        impl<'__a, #(#params),*> #private::Serialize for #wrapper<'__a, #(#args),*> #clause {
            fn serialize<__T: #private::Serializer>(
                &self,
                serializer: __T,
            ) -> ::core::result::Result<
                <__T as #private::Serializer>::Ok,
                <__T as #private::Serializer>::Error,
            > {
                #function(self.0, serializer)
            }
        }

        #[doc(hidden)]
        fn #name<#(#params,)* __S: #private::Serializer>(
            value: &#ty,
            serializer: __S,
        ) -> ::core::result::Result<
            <__S as #private::Serializer>::Ok,
            <__S as #private::Serializer>::Error,
        >
        #clause
        {
            #private::column(#marker, &#wrapper(value), serializer)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expanded(attr: TokenStream, item: TokenStream) -> String {
        expand(attr, item).expect("expands").to_string()
    }

    fn error(attr: TokenStream, item: TokenStream) -> String {
        expand(attr, item).expect_err("an error").to_string()
    }

    #[test]
    fn a_codec_field_serializes_through_a_marker_newtype() {
        let out = expanded(
            quote!(),
            quote! {
                #[derive(Serialize, Deserialize)]
                struct Row { #[column(codec = "zstd")] at: u64, plain: u8 }
            },
        );
        assert!(out.contains("serialize_with = \"__mopenzl_columns_row_0\""));
        assert!(out.contains("fn __mopenzl_columns_row_0"));
        assert!(out.contains("\"\\0mopenzl:codec=zstd\""));
        assert!(out.contains(":: mopenzl :: framing :: serde :: __private :: column"));
        assert!(
            !out.contains("# [column"),
            "the attribute is removed: {out}"
        );
        assert!(!out.contains("__mopenzl_columns_row_1"));
    }

    #[test]
    fn a_numbered_field_gets_its_alias_and_marker() {
        let out = expanded(
            quote!(),
            quote! {
                #[derive(serde::Serialize)]
                struct Row { #[column(id = 7, codec = "field_lz")] r#type: u64 }
            },
        );
        assert!(out.contains("alias = \"#7\""));
        assert!(out.contains("\"\\0mopenzl:id=7;codec=field_lz\""));
        assert!(out.contains("__mopenzl_columns_row_0"));
        let only_id = expanded(
            quote!(),
            quote! {
                #[derive(Serialize)]
                struct Row { #[column(id = 1)] a: u8 }
            },
        );
        assert!(only_id.contains("\"\\0mopenzl:id=1\""));
    }

    #[test]
    fn without_serialize_only_the_alias_is_added() {
        let out = expanded(
            quote!(),
            quote! {
                #[derive(Deserialize)]
                struct Row { #[column(id = 1, codec = "zstd")] a: u8 }
            },
        );
        assert!(out.contains("alias = \"#1\""));
        assert!(!out.contains("serialize_with"));
        assert!(!out.contains("fn "));
    }

    #[test]
    fn enum_variant_fields_are_marked_per_variant() {
        let out = expanded(
            quote!(),
            quote! {
                #[derive(Serialize)]
                enum Event {
                    Start { #[column(id = 1)] at: u64 },
                    Stop(#[column(codec = "zstd")] String),
                    Ping,
                }
            },
        );
        assert!(out.contains("fn __mopenzl_columns_event_0"));
        assert!(out.contains("fn __mopenzl_columns_event_1"));
    }

    #[test]
    fn the_crate_path_can_be_renamed() {
        let out = expanded(
            quote!(crate = "my::zl"),
            quote! {
                #[derive(Serialize)]
                struct Row { #[column(codec = "zstd")] a: u8 }
            },
        );
        assert!(out.contains("my :: zl :: framing :: serde :: __private"));
        assert!(
            error(
                quote!(path = "x"),
                quote!(
                    struct Row;
                )
            )
            .contains("crate = ")
        );
    }

    #[test]
    fn a_field_serializer_is_kept_inside_the_marker() {
        let out = expanded(
            quote!(),
            quote! {
                #[derive(Serialize, Deserialize)]
                struct Row {
                    #[serde(with = "hex", default)]
                    #[column(codec = "zstd")]
                    a: Vec<u8>,
                    #[serde(serialize_with = "as_text")]
                    #[column(codec = "zstd")]
                    b: u32,
                    #[serde(rename = "c2")]
                    #[column(id = 3)]
                    c: u8,
                }
            },
        );
        assert!(out.contains("deserialize_with = \"hex::deserialize\""));
        assert!(out.contains("hex :: serialize (self . 0 , serializer)"));
        assert!(out.contains("as_text (self . 0 , serializer)"));
        assert!(out.contains("rename = \"c2\""));
        assert!(!out.contains("with = \"hex\""));
        assert!(!out.contains("# [serde ()]"), "{out}");
    }

    #[test]
    fn generic_types_bound_the_marked_field() {
        let out = expanded(
            quote!(),
            quote! {
                #[derive(Serialize)]
                struct Row<T> { #[column(codec = "zstd")] value: T, #[serde(bound(serialize = "U: Clone"))] #[column(id = 1)] other: U }
            },
        );
        assert!(out.contains(
            "bound (serialize = \"T : :: mopenzl :: framing :: serde :: __private :: Serialize\")"
        ));
        assert_eq!(out.matches("bound (serialize").count(), 2, "{out}");
    }

    #[test]
    fn own_serializers_in_generic_types_get_a_generic_wrapper() {
        let out = expanded(
            quote!(),
            quote! {
                #[derive(Serialize)]
                #[serde(bound(serialize = "T: Clone"), rename_all = "camelCase")]
                struct Row<'a, T: Display + Into<U>, U = u8, const N: usize = 4>
                where
                    T: Debug,
                    U: Copy,
                    [u16; N]: Sized,
                {
                    #[serde(serialize_with = "as_text", bound(serialize = "T: Ord", deserialize = "T: Eq"))]
                    #[column(codec = "zstd")]
                    label: &'a T,
                    #[serde(with = "seq")]
                    #[column(id = 2)]
                    items: [u16; N],
                    plain: U,
                }
            },
        );
        // `label` mentions `'a` and `T`: they, and only bounds on them, carry over.
        assert!(out.contains("struct __MopenzlColumnsRow0 < '__a , 'a , T > (& '__a & 'a T) where T : Display , T : Debug , T : Clone , T : Ord ,"), "{out}");
        assert!(
            out.contains("fn __mopenzl_columns_row_0 < 'a , T , __S"),
            "{out}"
        );
        assert!(
            out.contains("__MopenzlColumnsRow0 < '__a , 'a , T >"),
            "{out}"
        );
        // `items` mentions only `N`; its default is dropped.
        assert!(out.contains("struct __MopenzlColumnsRow1 < '__a , const N : usize > (& '__a [u16 ; N]) where [u16 ; N] : Sized ,"), "{out}");
        assert!(out.contains("seq :: serialize (self . 0 , serializer)"));
        assert!(!out.contains("T : Into"));
    }

    #[test]
    fn a_wrapper_without_parameters_has_no_where_clause() {
        let out = expanded(
            quote!(),
            quote! {
                #[derive(Serialize)]
                struct Row<T> { #[serde(serialize_with = "f")] #[column(codec = "zstd")] at: u64, rest: T }
            },
        );
        assert!(
            out.contains("struct __MopenzlColumnsRow0 < '__a , > (& '__a u64) ;"),
            "{out}"
        );
    }

    #[test]
    fn serialize_bounds_are_read_from_either_form() {
        let pair: Meta = parse_quote!(bound = "T: Clone, U: Copy");
        assert_eq!(serialize_bound(&pair).unwrap().unwrap().len(), 2);
        let list: Meta = parse_quote!(bound(deserialize = "T: Eq"));
        assert!(serialize_bound(&list).unwrap().is_none());
        let flag: Meta = parse_quote!(bound);
        assert!(serialize_bound(&flag).is_err());
        let broken: Meta = parse_quote!(bound(serialize = 3));
        assert!(serialize_bound(&broken).is_err());
        let invalid: Meta = parse_quote!(bound = "T:: ::");
        assert!(serialize_bound(&invalid).is_err());
        let attrs: Vec<Attribute> = vec![
            parse_quote!(#[serde(bound = "T: Clone")]),
            parse_quote!(#[derive(Serialize)]),
        ];
        assert_eq!(container_bounds(&attrs).unwrap().len(), 1);
        let bad: Vec<Attribute> = vec![parse_quote!(#[serde(=)])];
        assert!(container_bounds(&bad).is_err());
    }

    #[test]
    fn mentions_names_identifiers_and_lifetimes() {
        let mut out = Vec::new();
        mentions(quote!(&'a Vec<(T, [u8; N])>), &mut out);
        assert_eq!(out, ["'a", "Vec", "T", "u8", "N"]);
        let params: Vec<GenericParam> = vec![
            parse_quote!('a),
            parse_quote!(T),
            parse_quote!(const N: usize),
        ];
        let names: Vec<String> = params.iter().map(param_name).collect();
        assert_eq!(names, ["'a", "T", "N"]);
    }

    #[test]
    fn invalid_columns_are_compile_errors() {
        let cases = [
            (
                quote!(
                    struct Row(#[column(id = 1)] u8);
                ),
                "tuple field",
            ),
            (
                quote!(
                    struct Row {
                        #[column(id = 1)]
                        a: u8,
                        #[column(id = 1)]
                        b: u8,
                    }
                ),
                "used twice",
            ),
            (
                quote!(
                    struct Row {
                        #[column(id = 1, id = 2)]
                        a: u8,
                    }
                ),
                "given twice",
            ),
            (
                quote!(
                    struct Row {
                        #[column(codec = "a", codec = "b")]
                        a: u8,
                    }
                ),
                "given twice",
            ),
            (
                quote!(
                    struct Row {
                        #[column(codec = "")]
                        a: u8,
                    }
                ),
                "graph name",
            ),
            (
                quote!(
                    struct Row {
                        #[column(level = 3)]
                        a: u8,
                    }
                ),
                "expected",
            ),
            (
                quote!(
                    struct Row {
                        #[column()]
                        a: u8,
                    }
                ),
                "expected",
            ),
            (
                quote!(
                    struct Row {
                        #[column(id = -1)]
                        a: u8,
                    }
                ),
                "invalid digit",
            ),
            (
                quote!(
                    struct Row {
                        #[serde(skip)]
                        #[column(id = 1)]
                        a: u8,
                    }
                ),
                "skips or flattens",
            ),
            (
                quote!(
                    struct Row {
                        #[serde(flatten)]
                        #[column(codec = "x")]
                        a: u8,
                    }
                ),
                "skips or flattens",
            ),
            (
                quote!(
                    struct Row {
                        #[serde(with = 3)]
                        #[column(codec = "x")]
                        a: u8,
                    }
                ),
                "expected a string",
            ),
            (
                quote!(
                    struct Row {
                        #[serde(with)]
                        #[column(codec = "x")]
                        a: u8,
                    }
                ),
                "name = ",
            ),
            (quote!(union U { a: u8 }), "structs and enums"),
            (
                quote!(
                    #[derive(Serialize = 1)]
                    struct Row;
                ),
                "expected",
            ),
        ];
        for (item, message) in cases {
            let error = error(quote!(), item.clone());
            assert!(error.contains(message), "{item}: {error}");
        }
    }

    #[test]
    fn markers_follow_the_encoder_format() {
        let column = |id: Option<u32>, codec: Option<&str>| Column {
            id: id.map(|id| (id, Span::call_site())),
            codec: codec.map(String::from),
        };
        assert_eq!(column(None, Some("zstd")).marker(), "\0mopenzl:codec=zstd");
        assert_eq!(column(Some(4), None).marker(), "\0mopenzl:id=4");
        assert_eq!(
            column(Some(4), Some("a;b")).marker(),
            "\0mopenzl:id=4;codec=a;b"
        );
    }

    #[test]
    fn names_become_snake_case() {
        assert_eq!(snake("HttpRequest"), "http_request");
        assert_eq!(snake("Row_A"), "row_a");
        assert_eq!(snake("x"), "x");
    }

    #[test]
    fn serde_arguments_must_be_strings() {
        let flag: Meta = parse_quote!(skip);
        assert!(string_value(&flag).is_err());
        let number: Meta = parse_quote!(with = 3);
        assert!(string_value(&number).is_err());
        let text: Meta = parse_quote!(with = "m");
        assert_eq!(string_value(&text).unwrap(), "m");
    }
}
