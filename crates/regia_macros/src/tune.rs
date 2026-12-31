// SPDX-License-Identifier: MPL-2.0
//! `#[derive(Tunable)]` (ADR-16389). The generated impl calls `regia_tune` by path so this crate
//! does not depend on it.

use proc_macro2::{Span, TokenStream as TokenStream2};
use quote::quote;
use syn::ext::IdentExt;
use syn::spanned::Spanned;
use syn::{Attribute, Data, DeriveInput, Expr, Fields, Ident, LitStr, Type};

use crate::parse_input;

/// Expands `#[derive(Tunable)]` after the nesting guard.
pub(crate) fn expand(tokens: TokenStream2) -> syn::Result<TokenStream2> {
    expand_input(&parse_input(tokens)?)
}

fn expand_input(input: &DeriveInput) -> syn::Result<TokenStream2> {
    let Data::Struct(data) = &input.data else {
        return Err(syn::Error::new(
            input.ident.span(),
            "Tunable supports structs only",
        ));
    };
    let Fields::Named(fields) = &data.fields else {
        return Err(syn::Error::new(
            input.ident.span(),
            "Tunable supports named fields only",
        ));
    };
    let struct_meta = parse_metas(&input.attrs)?;
    if let Some(at) = struct_meta.field_only_key() {
        return Err(syn::Error::new(
            at,
            "the struct tune attribute only accepts group and prefix",
        ));
    }
    let prefix = struct_meta.string("prefix")?.unwrap_or_default();
    let struct_group = struct_meta.string("group")?;

    let mut specs = Vec::new();
    let mut seeds = Vec::new();
    let mut applies = Vec::new();
    for field in &fields.named {
        let Some(ident) = &field.ident else {
            continue;
        };
        if !field.attrs.iter().any(|attr| attr.path().is_ident("tune")) {
            continue;
        }
        // A bare `#[tune]` tunes the field with every default; on the struct it says nothing and is an error.
        let with_keys = field
            .attrs
            .iter()
            .filter(|attr| !matches!(attr.meta, syn::Meta::Path(_)));
        let field_meta = parse_metas(with_keys)?;
        let ty = field_type(&field.ty)?;
        let built = build_field(ident, &ty, &prefix, struct_group.as_deref(), &field_meta)?;
        specs.push(built.spec);
        seeds.push(built.seed);
        applies.push(built.apply);
    }

    let name = &input.ident;
    let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();
    Ok(quote! {
        impl #impl_generics ::regia_tune::Tunable for #name #ty_generics #where_clause {
            fn dials() -> ::std::vec::Vec<::regia_tune::DialSpec> {
                vec![#(#specs),*]
            }

            fn seed(&self, set: &mut ::regia_tune::TuneSet) -> ::std::result::Result<(), ::regia_tune::TuneError> {
                #(#seeds)*
                Ok(())
            }

            fn apply(&mut self, set: &::regia_tune::TuneSet) {
                #(#applies)*
            }
        }
    })
}

struct Built {
    spec: TokenStream2,
    seed: TokenStream2,
    apply: TokenStream2,
}

struct FieldType {
    name: String,
    span: Span,
}

fn field_type(ty: &Type) -> syn::Result<FieldType> {
    let Type::Path(path) = ty else {
        return Err(syn::Error::new(
            ty.span(),
            "tune field type must be f32, i32, bool or u32",
        ));
    };
    if path.qself.is_some() || path.path.segments.len() != 1 {
        return Err(syn::Error::new(
            ty.span(),
            "tune field type must be f32, i32, bool or u32",
        ));
    }
    let seg = &path.path.segments[0];
    if !seg.arguments.is_empty() {
        return Err(syn::Error::new(
            ty.span(),
            "tune field type must be f32, i32, bool or u32",
        ));
    }
    let name = seg.ident.to_string();
    if !matches!(name.as_str(), "f32" | "i32" | "bool" | "u32") {
        return Err(syn::Error::new(
            ty.span(),
            "tune field type must be f32, i32, bool or u32",
        ));
    }
    Ok(FieldType {
        name,
        span: ty.span(),
    })
}

fn build_field(
    ident: &Ident,
    ty: &FieldType,
    prefix: &str,
    struct_group: Option<&str>,
    meta: &MetaMap,
) -> syn::Result<Built> {
    meta.reject_struct_keys()?;
    let id_text = match meta.string("id")? {
        Some(id) => id,
        // A dial id has no `#`, so `r#type` is named `type`.
        None => join_id(prefix, &ident.unraw().to_string()),
    };
    let group_text = match meta.string("group")? {
        Some(group) => group,
        None => struct_group
            .ok_or_else(|| {
                syn::Error::new(
                    ident.span(),
                    "tune field needs a group on the field or the struct",
                )
            })?
            .to_string(),
    };
    let kind_word = meta.literal("kind")?;
    let labels = meta.literal("labels")?;
    if let Some(at) = meta.key("labels").filter(|_| ty.name != "u32") {
        return Err(syn::Error::new(at, "labels belong on a choice dial"));
    }
    let (kind, register) = kind_tokens(ty, kind_word.as_ref(), labels.as_ref())?;
    let id_lit = LitStr::new(&id_text, ident.span());
    let group_lit = LitStr::new(&group_text, ident.span());
    let mut spec = quote! { ::regia_tune::DialSpec::new(#id_lit, #group_lit, #kind) };
    if let Some(label) = meta.expr("label")? {
        spec = quote! { #spec.label(#label) };
    }
    if let Some(unit) = meta.expr("unit")? {
        spec = quote! { #spec.unit(#unit) };
    }
    if let Some(note) = meta.expr("note")? {
        spec = quote! { #spec.note(#note) };
    }
    append_range(&mut spec, ty, meta)?;
    append_step(&mut spec, ty, meta)?;
    append_scale(&mut spec, ty, meta)?;
    append_hints(&mut spec, meta)?;
    if meta.flag("quick") {
        spec = quote! { #spec.quick() };
    }
    let seed = seed_stmt(register, &spec, ident);
    let apply = apply_stmt(ty, &id_lit, ident)?;
    Ok(Built { spec, seed, apply })
}

fn join_id(prefix: &str, field: &str) -> String {
    let prefix = prefix.trim_end_matches('.');
    if prefix.is_empty() {
        field.to_string()
    } else {
        format!("{prefix}.{field}")
    }
}

/// The dial kind of a field of type `ty` with these `kind` and `labels` values. A wrong value is an
/// error at that value; the field's type is where something missing is reported.
fn kind_tokens(
    ty: &FieldType,
    kind: Option<&LitStr>,
    labels: Option<&LitStr>,
) -> syn::Result<(TokenStream2, Register)> {
    let word = kind.map(LitStr::value);
    match (ty.name.as_str(), word.as_deref()) {
        ("f32", None | Some("f32")) => Ok((quote! { ::regia_tune::DialKind::F32 }, Register::F32)),
        ("f32", Some("multiplier")) => Ok((
            quote! { ::regia_tune::DialKind::Multiplier },
            Register::Multiplier,
        )),
        ("i32", None | Some("i32")) => Ok((quote! { ::regia_tune::DialKind::I32 }, Register::I32)),
        ("bool", None | Some("bool")) => Ok((quote! { ::regia_tune::DialKind::Bool }, Register::Bool)),
        ("u32", Some("choice")) => {
            let Some(labels) = labels else {
                return Err(syn::Error::new(
                    kind.map_or(ty.span, LitStr::span),
                    "a choice dial needs labels = \"a, b\"",
                ));
            };
            let parts =
                split_labels(&labels.value()).map_err(|message| syn::Error::new(labels.span(), message))?;
            let bits: Vec<TokenStream2> = parts
                .iter()
                .map(|part| {
                    let lit = LitStr::new(part, ty.span);
                    quote! { #lit.to_string() }
                })
                .collect();
            let tokens = quote! { ::regia_tune::DialKind::Choice { labels: ::std::vec![#(#bits),*] } };
            Ok((tokens, Register::Choice))
        }
        ("u32", _) => Err(syn::Error::new(
            kind.map_or(ty.span, LitStr::span),
            "a u32 dial needs kind = \"choice\"",
        )),
        (_, Some(other)) => Err(syn::Error::new(
            kind.map_or(ty.span, LitStr::span),
            format!("kind {other:?} does not match {}", ty.name),
        )),
        _ => Err(syn::Error::new(
            ty.span,
            "tune field type must be f32, i32, bool or u32",
        )),
    }
}

enum Register {
    F32,
    I32,
    Bool,
    Choice,
    Multiplier,
}

fn split_labels(labels: &str) -> Result<Vec<String>, String> {
    if labels.is_empty() {
        return Err("a choice dial needs at least one label".to_string());
    }
    let mut out = Vec::new();
    for part in labels.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err("a choice label is empty".to_string());
        }
        out.push(part.to_string());
    }
    if out.len() > 64 {
        return Err("a choice dial has more than 64 labels".to_string());
    }
    Ok(out)
}

fn append_range(spec: &mut TokenStream2, ty: &FieldType, meta: &MetaMap) -> syn::Result<()> {
    let min = meta.expr("min")?;
    let max = meta.expr("max")?;
    if ty.name == "bool" || ty.name == "u32" {
        if let Some(at) = meta.key("min").or(meta.key("max")) {
            return Err(syn::Error::new(
                at,
                "bool and choice dials do not take min or max",
            ));
        }
        return Ok(());
    }
    match (min, max) {
        (None, None) => Ok(()),
        (Some(min), Some(max)) => {
            *spec = quote! { #spec.range(#min, #max) };
            Ok(())
        }
        _ => Err(syn::Error::new(
            meta.key("min").or(meta.key("max")).unwrap_or(ty.span),
            "min and max are set together",
        )),
    }
}

fn append_step(spec: &mut TokenStream2, ty: &FieldType, meta: &MetaMap) -> syn::Result<()> {
    let Some(step) = meta.expr("step")? else {
        return Ok(());
    };
    if ty.name == "bool" || ty.name == "u32" {
        return Err(syn::Error::new(
            meta.key("step").unwrap_or(ty.span),
            "bool and choice dials do not take step",
        ));
    }
    *spec = quote! { #spec.step(#step) };
    Ok(())
}

fn append_scale(spec: &mut TokenStream2, ty: &FieldType, meta: &MetaMap) -> syn::Result<()> {
    let Some(scale) = meta.literal("scale")? else {
        return Ok(());
    };
    if ty.name == "bool" || ty.name == "u32" {
        return Err(syn::Error::new(
            meta.key("scale").unwrap_or(ty.span),
            "bool and choice dials do not take scale",
        ));
    }
    let scale_tokens = match scale.value().as_str() {
        "linear" => quote! { ::regia_tune::DialScale::Linear },
        "log" => quote! { ::regia_tune::DialScale::Log },
        other => return Err(syn::Error::new(scale.span(), format!("unknown scale {other:?}"))),
    };
    *spec = quote! { #spec.scale(#scale_tokens) };
    Ok(())
}

fn append_hints(spec: &mut TokenStream2, meta: &MetaMap) -> syn::Result<()> {
    let low = meta.expr("hint_low")?;
    let high = meta.expr("hint_high")?;
    if low.is_none() && high.is_none() {
        return Ok(());
    }
    let low = match low {
        Some(expr) => quote! { #expr },
        None => quote! { "" },
    };
    let high = match high {
        Some(expr) => quote! { #expr },
        None => quote! { "" },
    };
    *spec = quote! { #spec.hints(#low, #high) };
    Ok(())
}

fn seed_stmt(register: Register, spec: &TokenStream2, ident: &Ident) -> TokenStream2 {
    match register {
        Register::F32 => quote! { set.register_f32(#spec, self.#ident)?; },
        Register::I32 => quote! { set.register_i32(#spec, self.#ident)?; },
        Register::Bool => quote! { set.register_bool(#spec, self.#ident)?; },
        Register::Choice => quote! { set.register_choice(#spec, self.#ident)?; },
        Register::Multiplier => quote! { set.register_multiplier(#spec, self.#ident)?; },
    }
}

fn apply_stmt(ty: &FieldType, id_lit: &LitStr, ident: &Ident) -> syn::Result<TokenStream2> {
    let value = match ty.name.as_str() {
        "f32" => quote! { ::regia_tune::TuneValue::F32(value) | ::regia_tune::TuneValue::Multiplier(value) },
        "i32" => quote! { ::regia_tune::TuneValue::I32(value) },
        "bool" => quote! { ::regia_tune::TuneValue::Bool(value) },
        "u32" => quote! { ::regia_tune::TuneValue::Choice(value) },
        _ => {
            return Err(syn::Error::new(
                ty.span,
                "tune field type must be f32, i32, bool or u32",
            ));
        }
    };
    Ok(quote! {
        if let Some(#value) = set.get(#id_lit) {
            self.#ident = value;
        }
    })
}

/// One `key = value` of a `#[tune(..)]` attribute.
struct Pair {
    key: String,
    /// Where the key is written.
    at: Span,
    value: Expr,
}

struct MetaMap {
    pairs: Vec<Pair>,
    /// The keys without a value, and where each is written.
    flags: Vec<(String, Span)>,
}

impl MetaMap {
    /// Where the first key that only a field takes is written.
    fn field_only_key(&self) -> Option<Span> {
        self.pairs
            .iter()
            .find(|pair| pair.key != "group" && pair.key != "prefix")
            .map(|pair| pair.at)
            .or_else(|| self.flags.first().map(|(_, at)| *at))
    }

    /// Where `name` is written, when it is given a value.
    fn key(&self, name: &str) -> Option<Span> {
        self.pairs
            .iter()
            .find(|pair| pair.key == name)
            .map(|pair| pair.at)
    }

    fn reject_struct_keys(&self) -> syn::Result<()> {
        if let Some(at) = self.key("prefix") {
            return Err(syn::Error::new(at, "prefix belongs on the struct, not the field"));
        }
        Ok(())
    }

    fn flag(&self, name: &str) -> bool {
        self.flags.iter().any(|(flag, _)| flag == name)
    }

    fn expr(&self, name: &str) -> syn::Result<Option<Expr>> {
        let mut found = None;
        for pair in &self.pairs {
            if pair.key == name {
                if found.is_some() {
                    return Err(syn::Error::new(pair.at, format!("duplicate tune key {name}")));
                }
                found = Some(pair.value.clone());
            }
        }
        Ok(found)
    }

    fn string(&self, name: &str) -> syn::Result<Option<String>> {
        Ok(self.literal(name)?.map(|text| text.value()))
    }

    fn literal(&self, name: &str) -> syn::Result<Option<LitStr>> {
        self.expr(name)?.map(|expr| lit_string(&expr)).transpose()
    }
}

fn lit_string(expr: &Expr) -> syn::Result<LitStr> {
    match expr {
        Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Str(text),
            ..
        }) => Ok(text.clone()),
        _ => Err(syn::Error::new(expr.span(), "expected a string literal")),
    }
}

fn parse_metas<'a>(attrs: impl IntoIterator<Item = &'a Attribute>) -> syn::Result<MetaMap> {
    let mut pairs: Vec<Pair> = Vec::new();
    let mut flags: Vec<(String, Span)> = Vec::new();
    for attr in attrs {
        if !attr.path().is_ident("tune") {
            continue;
        }
        attr.parse_nested_meta(|nested| {
            let key = nested
                .path
                .get_ident()
                .ok_or_else(|| syn::Error::new(nested.path.span(), "tune key must be an identifier"))?
                .to_string();
            if !known_key(&key) {
                return Err(syn::Error::new(
                    nested.path.span(),
                    format!("unknown tune key {key}"),
                ));
            }
            if key == "quick" {
                if flags.iter().any(|(flag, _)| flag == "quick") {
                    return Err(syn::Error::new(nested.path.span(), "duplicate tune key quick"));
                }
                flags.push((key, nested.path.span()));
                return Ok(());
            }
            let value = nested.value()?;
            let value: Expr = value.parse()?;
            let at = nested.path.span();
            if pairs.iter().any(|existing| existing.key == key) {
                return Err(syn::Error::new(at, format!("duplicate tune key {key}")));
            }
            pairs.push(Pair { key, at, value });
            Ok(())
        })?;
    }
    Ok(MetaMap { pairs, flags })
}

fn known_key(key: &str) -> bool {
    matches!(
        key,
        "group"
            | "prefix"
            | "label"
            | "min"
            | "max"
            | "step"
            | "unit"
            | "scale"
            | "hint_low"
            | "hint_high"
            | "note"
            | "quick"
            | "kind"
            | "labels"
            | "id"
    )
}
