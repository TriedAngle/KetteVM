use proc_macro::TokenStream;
use quote::{format_ident, quote};
use syn::{
    Expr, Fields, GenericArgument, Ident, ItemStruct, LitStr, Path, PathArguments, Token, Type,
    parse::{Parse, ParseStream},
    parse_macro_input,
};

struct GcObjectArgs {
    crate_path: Option<Path>,
    layout: Option<Expr>,
    base: Option<Ident>,
    custom_matches: Option<Expr>,
    custom_visit: bool,
    hash: bool,
    custom_callable: bool,
    clone: bool,
}

impl Parse for GcObjectArgs {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let mut args = Self {
            crate_path: None,
            layout: None,
            base: None,
            custom_matches: None,
            custom_visit: false,
            hash: false,
            custom_callable: false,
            clone: false,
        };
        while !input.is_empty() {
            if input.peek(Token![crate]) {
                input.parse::<Token![crate]>()?;
                input.parse::<Token![=]>()?;
                args.crate_path = Some(input.parse()?);
            } else {
                let key: Ident = input.parse()?;
                match key.to_string().as_str() {
                    "layout" => {
                        input.parse::<Token![=]>()?;
                        args.layout = Some(input.parse()?);
                    }
                    "base" => {
                        input.parse::<Token![=]>()?;
                        args.base = Some(input.parse()?);
                    }
                    "custom_matches" => {
                        input.parse::<Token![=]>()?;
                        args.custom_matches = Some(input.parse()?);
                    }
                    "custom_visit" => args.custom_visit = true,
                    "hash" => args.hash = true,
                    "custom_callable" => args.custom_callable = true,
                    "clone" => args.clone = true,
                    other => {
                        return Err(syn::Error::new(
                            key.span(),
                            format!("unknown gc_object option `{other}`"),
                        ));
                    }
                }
            }
            if input.peek(Token![,]) {
                input.parse::<Token![,]>()?;
            }
        }
        Ok(args)
    }
}

enum SlotKind {
    None,
    Header,
    Slot,
    InlineArray,
}

fn is_smi_arg(args: &PathArguments) -> bool {
    let PathArguments::AngleBracketed(ab) = args else {
        return false;
    };
    if ab.args.len() != 1 {
        return false;
    }
    let GenericArgument::Type(Type::Path(tp)) = &ab.args[0] else {
        return false;
    };
    tp.path
        .segments
        .last()
        .is_some_and(|seg| seg.ident == "Smi")
}

fn classify_field(ty: &Type) -> SlotKind {
    let Type::Path(tp) = ty else {
        return SlotKind::None;
    };
    let Some(seg) = tp.path.segments.last() else {
        return SlotKind::None;
    };
    match seg.ident.to_string().as_str() {
        "Header" => SlotKind::Header,
        "GcSlot" => {
            if is_smi_arg(&seg.arguments) {
                SlotKind::None
            } else {
                SlotKind::Slot
            }
        }
        "InlineArray" => SlotKind::InlineArray,
        _ => SlotKind::None,
    }
}

/// Generates `#[repr(C)]`, `ObjectVtable`, `GcObject`, `GcAlloc`, `FixedLayout`, and `EdgeVisitable`.
#[proc_macro_attribute]
pub fn gc_object(attr: TokenStream, item: TokenStream) -> TokenStream {
    expand_gc_object(attr, item, syn::parse_quote!(::vm_core))
}

/// Same as `#[gc_object]`, defaulting to `::vm`.
#[proc_macro_attribute]
pub fn vm_gc_object(attr: TokenStream, item: TokenStream) -> TokenStream {
    expand_gc_object(attr, item, syn::parse_quote!(::vm))
}

fn expand_gc_object(attr: TokenStream, item: TokenStream, default_crate: Path) -> TokenStream {
    let args = parse_macro_input!(attr as GcObjectArgs);
    let mut input = parse_macro_input!(item as ItemStruct);

    let has_repr_c = input.attrs.iter().any(|a| a.path().is_ident("repr"));
    if !has_repr_c {
        input.attrs.push(syn::parse_quote!(#[repr(C)]));
    }

    let name = &input.ident;
    let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();
    let vtable_ident = format_ident!("__GC_VTABLE_{}", name.to_string().to_uppercase());
    let vtable_name = LitStr::new(&name.to_string(), name.span());

    let Fields::Named(fields) = &input.fields else {
        return syn::Error::new_spanned(&input, "#[gc_object] requires a struct with named fields")
            .to_compile_error()
            .into();
    };

    let krate = args.crate_path.unwrap_or(default_crate);

    let mut visit_stmts = Vec::new();
    for field in &fields.named {
        let ident = field.ident.as_ref().unwrap();
        if args.base.as_ref().is_some_and(|b| b == ident) {
            visit_stmts.push(quote!(#krate::EdgeVisitable::visit_edges(&self.#ident, visitor);));
            continue;
        }
        match classify_field(&field.ty) {
            SlotKind::Header => {
                visit_stmts.push(quote!(visitor.visit(self.#ident.map.as_raw());));
            }
            SlotKind::Slot => {
                visit_stmts.push(quote!(visitor.visit(self.#ident.as_raw());));
            }
            SlotKind::InlineArray => {
                visit_stmts
                    .push(quote!(#krate::EdgeVisitable::visit_edges(&self.#ident, visitor);));
            }
            SlotKind::None => {}
        }
    }

    let fixed_layout = if args.layout.is_some() {
        quote!(None)
    } else {
        quote!(Some(::core::alloc::Layout::new::<#name>()))
    };
    let mut vtable_expr = quote!(#krate::ObjectVtable::new::<#name>(#vtable_name, #fixed_layout));
    if args.hash {
        vtable_expr = quote!(#vtable_expr.with_hash::<#name>());
    }
    if args.custom_callable {
        vtable_expr = quote!(#vtable_expr.with_custom_callable::<#name>());
    }
    if args.clone {
        vtable_expr = quote!(#vtable_expr.with_clone::<#name>());
    }

    let header_expr = match &args.base {
        Some(base) => quote!(&self.#base.header),
        None => quote!(&self.header),
    };
    let matches_body = match &args.custom_matches {
        Some(expr) => quote!(#expr),
        None => quote!(::core::ptr::eq(map.vtable(), &#vtable_ident)),
    };
    let layout_body = match &args.layout {
        Some(expr) => quote!(#expr),
        None => quote!(::core::alloc::Layout::new::<Self>()),
    };

    let fixed_layout_impl = if args.layout.is_some() {
        quote!()
    } else {
        quote! {
            unsafe impl #impl_generics #krate::FixedLayout for #name #ty_generics #where_clause {}
        }
    };

    let visit_impl = if args.custom_visit {
        quote!()
    } else {
        quote! {
            impl #impl_generics #krate::EdgeVisitable for #name #ty_generics #where_clause {
                fn visit_edges(&self, visitor: &mut dyn #krate::Visitor) {
                    #(#visit_stmts)*
                }
            }
        }
    };

    let expanded = quote! {
        #input

        static #vtable_ident: #krate::ObjectVtable = #vtable_expr;

        unsafe impl #impl_generics #krate::GcObject for #name #ty_generics #where_clause {
            #[inline(always)]
            fn matches_map(map: &#krate::Map) -> bool {
                #matches_body
            }

            #[inline(always)]
            fn header(&self) -> &#krate::Header {
                #header_expr
            }
        }

        impl #impl_generics #krate::GcAlloc for #name #ty_generics #where_clause {
            const VTABLE: &'static #krate::ObjectVtable = &#vtable_ident;
            const FIXED_LAYOUT: Option<::core::alloc::Layout> = #fixed_layout;

            #[inline(always)]
            fn layout(&self) -> ::core::alloc::Layout {
                #layout_body
            }
        }

        #fixed_layout_impl

        #visit_impl
    };

    expanded.into()
}
