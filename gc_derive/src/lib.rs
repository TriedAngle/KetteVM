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
    vtable_type: Option<Type>,
    vtable_name: Option<LitStr>,
    base: Option<Ident>,
    custom_matches: Option<Expr>,
    custom_visit: bool,
    leaf: bool,
    hash: bool,
    custom_callable: bool,
}

impl Parse for GcObjectArgs {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let mut args = Self {
            crate_path: None,
            layout: None,
            vtable_type: None,
            vtable_name: None,
            base: None,
            custom_matches: None,
            custom_visit: false,
            leaf: false,
            hash: false,
            custom_callable: false,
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
                    "vtable_type" => {
                        input.parse::<Token![=]>()?;
                        args.vtable_type = Some(input.parse()?);
                    }
                    "vtable_name" => {
                        input.parse::<Token![=]>()?;
                        args.vtable_name = Some(input.parse()?);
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
                    "leaf" => args.leaf = true,
                    "hash" => args.hash = true,
                    "custom_callable" => args.custom_callable = true,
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
        _ => SlotKind::None,
    }
}

/// Generates `#[repr(C)]`, `ObjectVtable`, `GcObject`, `GcAlloc`, `FixedLayout`, and `EdgeVisitable`.
#[proc_macro_attribute]
pub fn gc_object(attr: TokenStream, item: TokenStream) -> TokenStream {
    let args = parse_macro_input!(attr as GcObjectArgs);
    let mut input = parse_macro_input!(item as ItemStruct);

    let has_repr_c = input.attrs.iter().any(|a| a.path().is_ident("repr"));
    if !has_repr_c {
        input.attrs.push(syn::parse_quote!(#[repr(C)]));
    }

    let name = &input.ident;
    let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();
    let vtable_ident = format_ident!("__GC_VTABLE_{}", name.to_string().to_uppercase());
    let vtable_name = args
        .vtable_name
        .clone()
        .unwrap_or_else(|| LitStr::new(&name.to_string(), name.span()));
    let vtable_ty = match &args.vtable_type {
        Some(ty) => quote!(#ty),
        None => quote!(#name #ty_generics),
    };

    let Fields::Named(fields) = &input.fields else {
        return syn::Error::new_spanned(&input, "#[gc_object] requires a struct with named fields")
            .to_compile_error()
            .into();
    };

    let mut visit_stmts = Vec::new();
    let mut has_non_header_edges = false;
    for field in &fields.named {
        let ident = field.ident.as_ref().unwrap();
        if args.base.as_ref().is_some_and(|b| b == ident) {
            visit_stmts.push(quote!(self.#ident.visit_edges(visitor);));
            has_non_header_edges = true;
            continue;
        }
        match classify_field(&field.ty) {
            SlotKind::Header => {
                visit_stmts.push(quote!(visitor.visit(self.#ident.map.as_raw());));
            }
            SlotKind::Slot => {
                visit_stmts.push(quote!(visitor.visit(self.#ident.as_raw());));
                has_non_header_edges = true;
            }
            SlotKind::None => {}
        }
    }

    let krate = match &args.crate_path {
        Some(path) => quote!(#path),
        None => quote!(crate),
    };
    let is_leaf = args.leaf || (!args.custom_visit && !has_non_header_edges);
    let vtable_ctor = if is_leaf {
        quote!(#krate::ObjectVtable::leaf::<#vtable_ty>)
    } else {
        quote!(#krate::ObjectVtable::new::<#vtable_ty>)
    };
    let fixed_layout = if args.layout.is_some() {
        quote!(None)
    } else {
        quote!(Some(core::alloc::Layout::new::<#vtable_ty>()))
    };
    let mut vtable_expr = quote!(#vtable_ctor(#vtable_name, #fixed_layout));
    if args.hash {
        vtable_expr = quote!(#vtable_expr.with_hash::<#vtable_ty>());
    }
    if args.custom_callable {
        vtable_expr = quote!(#vtable_expr.with_custom_callable::<#vtable_ty>());
    }

    let header_expr = match &args.base {
        Some(base) => quote!(&self.#base.header),
        None => quote!(&self.header),
    };
    let matches_body = match &args.custom_matches {
        Some(expr) => quote!(#expr),
        None => quote!(core::ptr::eq(map.vtable(), &#vtable_ident)),
    };
    let layout_body = match &args.layout {
        Some(expr) => quote!(#expr),
        None => quote!(core::alloc::Layout::new::<Self>()),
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
            const FIXED_LAYOUT: Option<core::alloc::Layout> = #fixed_layout;

            #[inline(always)]
            fn layout(&self) -> core::alloc::Layout {
                #layout_body
            }
        }

        #fixed_layout_impl

        #visit_impl
    };

    expanded.into()
}
