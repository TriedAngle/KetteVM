//! Proc macros for interpreter opcode handlers and dispatch tables.
//!
//! `#[handler(Opcode)]` and `#[handler]` rewrite a `fn op(frame: Frame)` body
//! into the tail-call and/or match-loop backend signatures.

use proc_macro::TokenStream;
use proc_macro2::{
    Delimiter, Group, Ident, Punct, Spacing, Span, TokenStream as TokenStream2, TokenTree,
};
use quote::{format_ident, quote};
use syn::{parse_macro_input, spanned::Spanned};

mod tables;

#[proc_macro]
pub fn tail_call_table(input: TokenStream) -> TokenStream {
    tables::tail_call_table(input)
}

#[proc_macro]
pub fn loop_call_table(input: TokenStream) -> TokenStream {
    tables::loop_call_table(input)
}

#[proc_macro]
pub fn match_step(input: TokenStream) -> TokenStream {
    tables::match_step(input)
}

const EXITS: &[&str] = &[
    "next",
    "dispatch",
    "tail",
    "reenter",
    "dispatch_frame",
    "call_enter",
    "enter_frame",
    "throw_at",
];

const PARAM_NAMES: &[&str] = &[
    "ip", "regs", "acc", "ctx", "table", "roots", "float", "STRIDE",
];

#[derive(Clone)]
enum HandlerForm {
    Dispatch(Ident),
    Trampoline,
}

impl HandlerForm {
    fn op(&self) -> Option<&Ident> {
        match self {
            HandlerForm::Dispatch(op) => Some(op),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Backend {
    Both,
    TailCall,
    LoopMatch,
}

fn parse_handler_attr(attr: TokenStream) -> syn::Result<(HandlerForm, Backend)> {
    let tts: Vec<TokenTree> = TokenStream2::from(attr).into_iter().collect();
    if tts.is_empty() {
        return Ok((HandlerForm::Trampoline, Backend::TailCall));
    }
    let op = match &tts[0] {
        TokenTree::Ident(i) => Ident::new(&i.to_string(), i.span()),
        _ => {
            return Err(syn::Error::new(
                tts[0].span(),
                "#[handler] expects an Opcode variant",
            ));
        }
    };
    let form = HandlerForm::Dispatch(op);
    let backend = match tts.as_slice() {
        [_] => Backend::Both,
        [_, TokenTree::Punct(p), TokenTree::Ident(mode)] if p.as_char() == ',' => {
            match mode.to_string().as_str() {
                "tail_call" => Backend::TailCall,
                "loop_match" => Backend::LoopMatch,
                other => {
                    return Err(syn::Error::new(
                        mode.span(),
                        format!(
                            "unknown handler backend `{other}` (use `tail_call` or `loop_match`)"
                        ),
                    ));
                }
            }
        }
        _ => {
            return Err(syn::Error::new(
                Span::call_site(),
                "#[handler] takes `Opcode`, `Opcode, tail_call`, or `Opcode, loop_match`",
            ));
        }
    };
    Ok((form, backend))
}

#[proc_macro_attribute]
pub fn handler(attr: TokenStream, item: TokenStream) -> TokenStream {
    let mut func: syn::ItemFn = parse_macro_input!(item as syn::ItemFn);
    func.attrs.retain(|a| !a.path().is_ident("handler"));
    let (form, backend) = match parse_handler_attr(attr) {
        Ok(v) => v,
        Err(err) => return err.to_compile_error().into(),
    };
    let became = match backend {
        Backend::TailCall | Backend::Both => Some(match expand(form.clone(), &func) {
            Ok(tokens) => tokens,
            Err(err) => return err.to_compile_error().into(),
        }),
        Backend::LoopMatch => None,
    };
    let mat = match backend {
        Backend::TailCall => None,
        Backend::Both | Backend::LoopMatch => {
            let Some(op) = form.op() else {
                unreachable!("an opcode form is required for the match backend")
            };
            Some(match expand_match(op, &func, backend == Backend::Both) {
                Ok(tokens) => tokens,
                Err(err) => return err.to_compile_error().into(),
            })
        }
    };
    match (became, mat) {
        (Some(b), Some(m)) => quote!(#b #m).into(),
        (Some(b), None) => b.into(),
        (None, Some(m)) => m.into(),
        (None, None) => unreachable!(),
    }
}

#[proc_macro_attribute]
pub fn handler_tail_call(attr: TokenStream, item: TokenStream) -> TokenStream {
    handler_forced(attr, item, Backend::TailCall)
}

#[proc_macro_attribute]
pub fn handler_loop_match(attr: TokenStream, item: TokenStream) -> TokenStream {
    handler_forced(attr, item, Backend::LoopMatch)
}

fn handler_forced(attr: TokenStream, item: TokenStream, backend: Backend) -> TokenStream {
    let mut func: syn::ItemFn = parse_macro_input!(item as syn::ItemFn);
    func.attrs.retain(|a| {
        !a.path().is_ident("handler")
            && !a.path().is_ident("handler_tail_call")
            && !a.path().is_ident("handler_loop_match")
    });
    let op = match syn::parse::<Ident>(attr) {
        Ok(op) => op,
        Err(_) => {
            return syn::Error::new(Span::call_site(), "expected an Opcode variant")
                .to_compile_error()
                .into();
        }
    };
    let form = HandlerForm::Dispatch(op);
    match backend {
        Backend::TailCall => match expand(form, &func) {
            Ok(tokens) => tokens.into(),
            Err(err) => err.to_compile_error().into(),
        },
        Backend::LoopMatch => {
            let Some(op) = form.op() else { unreachable!() };
            match expand_match(op, &func, true) {
                Ok(tokens) => tokens.into(),
                Err(err) => err.to_compile_error().into(),
            }
        }
        Backend::Both => unreachable!("handler_forced is only for one backend"),
    }
}

fn expand(form: HandlerForm, func: &syn::ItemFn) -> syn::Result<TokenStream2> {
    let (recv, ret) = validate_sig(func)?;
    let name = &func.sig.ident;
    let vis = &func.vis;
    let block = &func.block;
    let attrs = &func.attrs;
    let mut rw = Rewriter {
        op: form.op().cloned(),
        recv: recv.to_string(),
        mut_acc: false,
        mut_float: false,
    };
    let body = rw.rewrite(quote!(#block));
    let acc = if rw.mut_acc {
        quote!(mut acc)
    } else {
        quote!(acc)
    };
    let float = if rw.mut_float {
        quote!(mut float)
    } else {
        quote!(float)
    };
    let host_pc = if name.to_string().starts_with("slow_") {
        quote!(ctx.state().set_host_pc(ip as usize - ctx.code_ptr() as usize);)
    } else {
        quote!()
    };
    Ok(quote! {
        #(#attrs)*
        #[rustfmt::skip]
        #[allow(clippy::not_unsafe_ptr_arg_deref)]
        #[rustc_align(32)]
        #vis extern "rust-preserve-none" fn #name<'h, const STRIDE: usize>(
            ip: *const u8,
            regs: Regs,
            #acc: Acc,
            ctx: &mut Ctx<'_>,
            table: TableArg<'h>,
            roots: RootsArg<'h>,
            #float: FloatReg,
        ) #ret {
            #host_pc
            #body
        }
    })
}

fn validate_sig(func: &syn::ItemFn) -> syn::Result<(Ident, TokenStream2)> {
    let sig = &func.sig;
    if !sig.generics.params.is_empty() || sig.generics.where_clause.is_some() {
        return Err(syn::Error::new(
            sig.generics.span(),
            "#[handler] fns take no generics",
        ));
    }
    if sig.inputs.len() != 1 {
        return Err(syn::Error::new(
            sig.span(),
            "#[handler] fns take exactly one `<name>: Frame` parameter",
        ));
    }
    let syn::FnArg::Typed(pat) = &sig.inputs[0] else {
        return Err(syn::Error::new(sig.span(), "#[handler] fns have no `self`"));
    };
    let syn::Pat::Ident(pi) = &*pat.pat else {
        return Err(syn::Error::new(
            pat.span(),
            "the #[handler] receiver must be a plain identifier",
        ));
    };
    let recv = &pi.ident;
    if PARAM_NAMES.contains(&recv.to_string().as_str()) {
        return Err(syn::Error::new(
            recv.span(),
            format!("receiver name `{recv}` collides with a generated parameter"),
        ));
    }
    if !matches!(&*pat.ty, syn::Type::Path(tp) if tp.path.is_ident("Frame")) {
        return Err(syn::Error::new(
            pat.span(),
            "#[handler] takes a single `<name>: Frame` parameter",
        ));
    }
    let ret = match &sig.output {
        syn::ReturnType::Default => quote!(-> Acc),
        syn::ReturnType::Type(_, ty) if matches!(&**ty, syn::Type::Never(_)) => quote!(-> !),
        syn::ReturnType::Type(_, ty) if matches!(&**ty, syn::Type::Path(tp) if tp.path.is_ident("Acc")) =>
        {
            quote!(-> Acc)
        }
        syn::ReturnType::Type(_, ty) => {
            return Err(syn::Error::new(ty.span(), "#[handler] fns return `Acc`"));
        }
    };
    Ok((recv.clone(), ret))
}

struct Rewriter {
    op: Option<Ident>,
    recv: String,
    mut_acc: bool,
    mut_float: bool,
}

impl Rewriter {
    fn rewrite(&mut self, tokens: TokenStream2) -> TokenStream2 {
        let tts: Vec<TokenTree> = tokens.into_iter().collect();
        let mut out: Vec<TokenTree> = Vec::with_capacity(tts.len());
        let mut i = 0;
        while i < tts.len() {
            if let Some((method, turbo, args, group, next)) = match_method(&tts, i, &self.recv) {
                let args = self.rewrite(args);
                let bang = method.span();
                match self.expand_method(&method, turbo, args) {
                    Ok(ts) => out.extend(respan_exit(ts, bang, group)),
                    Err(err) => out.extend(err.to_compile_error()),
                }
                i = next;
            } else if let Some((name, bang, args, group, next)) = match_exit(&tts, i) {
                let args = self.rewrite(args);
                match self.expand_exit(&name, args) {
                    Ok(ts) => out.extend(respan_exit(ts, bang, group)),
                    Err(err) => out.extend(err.to_compile_error()),
                }
                i = next;
            } else {
                match &tts[i] {
                    TokenTree::Group(g) => {
                        let mut ng = Group::new(g.delimiter(), self.rewrite(g.stream()));
                        ng.set_span(g.span());
                        out.push(TokenTree::Group(ng));
                    }
                    t => out.push(t.clone()),
                }
                i += 1;
            }
        }
        out.into_iter().collect()
    }

    fn expand_exit(&mut self, name: &Ident, args: TokenStream2) -> syn::Result<TokenStream2> {
        if matches!(name.to_string().as_str(), "next" | "reenter") && self.op.is_none() {
            return Err(syn::Error::new(
                name.span(),
                format!(
                    "`{name}!` advances past the instruction, which needs the opcode: use #[handler(Opcode)]"
                ),
            ));
        }
        let op = self.op.as_ref();
        match name.to_string().as_str() {
            "next" => {
                no_args(name, &args)?;
                let op = op.unwrap();
                Ok(quote!(#name!(#op, ip, regs, ctx, table, roots, float, acc)))
            }
            "dispatch" => {
                let p = one_arg(name, args)?;
                Ok(quote!(#name!(#p, acc, regs, ctx, table, roots, float)))
            }
            "tail" => {
                let path = one_arg(name, args)?;
                reject_turbofish(name, &path)?;
                Ok(quote!(#name!(ip, regs, acc, ctx, table, roots, float, #path::<STRIDE>)))
            }
            "reenter" => {
                let op = op.unwrap();
                match split_args(args).as_slice() {
                    [pc] if !pc.is_empty() => {
                        Ok(quote!(#name!(#op, #pc, regs, acc, ctx, table, roots, float)))
                    }
                    [pc, res] if !pc.is_empty() && !res.is_empty() => Ok(quote!(
                        #name!(result: #op, #pc, #res, regs, ctx, table, roots, float)
                    )),
                    _ => Err(syn::Error::new(
                        name.span(),
                        "`reenter!` takes `(pc)` or `(pc, result)`",
                    )),
                }
            }
            "dispatch_frame" => {
                let pc = one_arg(name, args)?;
                Ok(quote!(#name!(#pc, acc, ctx, table, roots, float)))
            }
            "call_enter" => {
                if self.op.is_none() {
                    return Err(syn::Error::new(
                        name.span(),
                        "`call_enter!` advances past the instruction, which needs the opcode: \
                         use #[handler(Opcode)]",
                    ));
                }
                let op = self.op.as_ref().unwrap();
                let (result, pc) = match split_args(args).as_slice() {
                    [r, p] if !r.is_empty() && !p.is_empty() => (r.clone(), p.clone()),
                    _ => {
                        return Err(syn::Error::new(
                            name.span(),
                            "`call_enter(result, pc)` takes exactly two arguments",
                        ));
                    }
                };
                Ok(quote!(
                    #name!(#op, #result, #pc, regs, acc, ctx, table, roots, float)
                ))
            }
            "enter_frame" => match split_args(args).as_slice() {
                [code_ptr, new_regs] if !code_ptr.is_empty() && !new_regs.is_empty() => Ok(quote!(
                    #name!(#code_ptr, #new_regs, ctx, table, roots, float)
                )),
                _ => Err(syn::Error::new(
                    name.span(),
                    "`enter_frame!(code_ptr, regs)` takes two arguments",
                )),
            },
            "throw_at" => {
                let pc = one_arg(name, args)?;
                Ok(quote!(#name!(#pc, regs, acc, ctx, table, roots, float)))
            }
            _ => unreachable!("match_exit only yields known exit names"),
        }
    }

    fn expand_method(
        &mut self,
        method: &Ident,
        turbo: Option<TokenStream2>,
        args: TokenStream2,
    ) -> syn::Result<TokenStream2> {
        let op = &self.op;
        match method.to_string().as_str() {
            "ip" => no_args(method, &args).map(|_| quote!(#method!(ip))),
            "regs" => no_args(method, &args).map(|_| quote!(#method!(regs))),
            "acc" => no_args(method, &args).map(|_| quote!(#method!(acc, ctx))),
            "float" => no_args(method, &args).map(|_| quote!(#method!(float))),
            "pc" => no_args(method, &args).map(|_| quote!(#method!(ip, ctx))),
            "ctx" => no_args(method, &args).map(|_| quote!(ctx)),
            "ctx_ref" => no_args(method, &args).map(|_| quote!(&*ctx)),

            "opcode_check" => {
                if self.op.is_none() {
                    return Err(syn::Error::new(
                        method.span(),
                        "`opcode_check` asserts the instruction against a known opcode: use #[handler(Opcode)]",
                    ));
                }
                no_args(method, &args)
                    .map(|_| quote!(unsafe { Ops::<STRIDE>::new(ip, Opcode::#op) }))
            }

            "set_acc" | "set_acc_smi" | "set_acc_result" => {
                self.mut_acc = true;
                one_arg(method, args).map(|a| quote!(#method!(acc, #a)))
            }
            "set_float" => {
                self.mut_float = true;
                one_arg(method, args).map(|a| quote!(#method!(float, #a)))
            }

            "signed" | "unsigned" => {
                no_args(method, &args)?;
                let n = const_arg(method, turbo)?;
                match op {
                    Some(op) => Ok(quote!(
                        unsafe { Ops::<STRIDE>::new(ip, Opcode::#op).#method::<#n>() }
                    )),
                    None => Ok(quote!(Ops::<STRIDE>::from_ip(ip).#method::<#n>())),
                }
            }

            "next" | "dispatch" | "tail" | "reenter" | "dispatch_frame" => Err(syn::Error::new(
                method.span(),
                format!("`{method}` is a control transfer: write `{method}!(..)` instead"),
            )),

            _ => Err(syn::Error::new(
                method.span(),
                format!(
                    "unknown `Frame` method `{method}`: use `frame.ctx().{method}(..)` for context access"
                ),
            )),
        }
    }
}

struct MatchRewriter {
    op: Ident,
    recv: String,
    prefixed: bool,
}

impl MatchRewriter {
    fn rewrite(&mut self, tokens: TokenStream2) -> TokenStream2 {
        let tts: Vec<TokenTree> = tokens.into_iter().collect();
        let mut out: Vec<TokenTree> = Vec::with_capacity(tts.len());
        let mut i = 0;
        while i < tts.len() {
            if let Some((method, turbo, args, group, next)) = match_method(&tts, i, &self.recv) {
                let args = self.rewrite(args);
                let bang = method.span();
                match self.expand_method(&method, turbo, args) {
                    Ok(ts) => out.extend(respan_exit(ts, bang, group)),
                    Err(err) => out.extend(err.to_compile_error()),
                }
                i = next;
            } else if let Some((name, bang, args, group, next)) = match_exit(&tts, i) {
                let args = self.rewrite(args);
                match self.expand_exit(&name, args) {
                    Ok(ts) => out.extend(respan_exit(ts, bang, group)),
                    Err(err) => out.extend(err.to_compile_error()),
                }
                i = next;
            } else {
                match &tts[i] {
                    TokenTree::Group(g) => {
                        let mut ng = Group::new(g.delimiter(), self.rewrite(g.stream()));
                        ng.set_span(g.span());
                        out.push(TokenTree::Group(ng));
                    }
                    t => out.push(t.clone()),
                }
                i += 1;
            }
        }
        out.into_iter().collect()
    }

    fn expand_method(
        &mut self,
        method: &Ident,
        turbo: Option<TokenStream2>,
        args: TokenStream2,
    ) -> syn::Result<TokenStream2> {
        let op = &self.op;
        match method.to_string().as_str() {
            "ip" => no_args(method, &args).map(|_| quote!(ip)),
            "regs" => no_args(method, &args).map(|_| quote!(regs)),
            "acc" => no_args(method, &args).map(|_| quote!(acc.get(ctx.heap()))),
            "float" => no_args(method, &args).map(|_| quote!(float)),
            "pc" => no_args(method, &args).map(|_| quote!(ip as usize - ctx.code_ptr() as usize)),
            "ctx" => no_args(method, &args).map(|_| quote!(ctx)),
            "ctx_ref" => no_args(method, &args).map(|_| quote!(&*ctx)),

            "opcode_check" => no_args(method, &args)
                .map(|_| quote!(unsafe { vm_core::Ops::<STRIDE>::new(ip, bytecode::Opcode::#op) })),

            "set_acc" => one_arg(method, args).map(|a| quote!(*acc = vm_core::Acc::set(#a))),
            "set_acc_smi" => {
                one_arg(method, args).map(|a| quote!(*acc = vm_core::Acc::from_smi_bits(#a)))
            }
            "set_acc_result" => {
                one_arg(method, args).map(|a| quote!(*acc = vm_core::Acc::from_result(#a)))
            }
            "set_float" => one_arg(method, args).map(|a| quote!(float = #a)),

            "signed" | "unsigned" => {
                no_args(method, &args)?;
                let n = const_arg(method, turbo)?;
                Ok(quote!(
                    unsafe { vm_core::Ops::<STRIDE>::new(ip, bytecode::Opcode::#op).#method::<#n>() }
                ))
            }

            "next" | "dispatch" | "tail" | "reenter" | "dispatch_frame" => Err(syn::Error::new(
                method.span(),
                format!("`{method}` is a control transfer: write `{method}!(..)` instead"),
            )),

            _ => Err(syn::Error::new(
                method.span(),
                format!(
                    "unknown `Frame` method `{method}`: use `frame.ctx().{method}(..)` for context access"
                ),
            )),
        }
    }

    fn expand_exit(&mut self, name: &Ident, args: TokenStream2) -> syn::Result<TokenStream2> {
        let op = &self.op;
        match name.to_string().as_str() {
            "next" => {
                no_args(name, &args)?;
                Ok(quote!(
                    return unsafe {
                        ip.add(
                            vm_core::Ops::<STRIDE>::base()
                                + STRIDE * const { bytecode::Opcode::#op.operands().len() },
                        )
                    };
                ))
            }
            "dispatch" => {
                let p = one_arg(name, args)?;
                Ok(quote!(return #p;))
            }
            "tail" => {
                let path = one_arg(name, args)?;
                reject_turbofish(name, &path)?;
                let mut target: syn::Path = syn::parse2(path)?;
                if target.is_ident("throw_dispatch") {
                    return Ok(quote!(
                        return {
                            let __pc = ip as usize - ctx.code_ptr() as usize;
                            ctx.set_throw_pc(__pc);
                            loop_match::throw_ptr()
                        };
                    ));
                }
                if self.prefixed {
                    let single_seg = target.segments.len() == 1;
                    let last = target.segments.last_mut().unwrap();
                    let is_single_slow = single_seg && last.ident.to_string().starts_with("slow_");
                    last.ident = format_ident!("match_{}", last.ident);
                    if is_single_slow {
                        let seg = last.clone();
                        return Ok(quote!(
                            return slow::#seg::<STRIDE>(ip, regs, acc, ctx, roots, float);
                        ));
                    }
                }
                Ok(quote!(
                    return #target::<STRIDE>(ip, regs, acc, ctx, roots, float);
                ))
            }
            "reenter" => match split_args(args).as_slice() {
                [pc] if !pc.is_empty() => Ok(quote!(
                    return {
                        let __pc = #pc;
                        let __next_pc = __pc
                            + vm_core::Ops::<STRIDE>::base()
                            + STRIDE * const { bytecode::Opcode::#op.operands().len() };
                        loop_match::reenter_acc(ctx, regs, acc, __pc, __next_pc)
                    };
                )),
                [pc, res] if !pc.is_empty() && !res.is_empty() => Ok(quote!(
                    return {
                        let __pc = #pc;
                        let __next_pc = __pc
                            + vm_core::Ops::<STRIDE>::base()
                            + STRIDE * const { bytecode::Opcode::#op.operands().len() };
                        match #res {
                            Ok(__v) => {
                                *acc = vm_core::Acc::set(__v);
                                loop_match::reenter_acc(ctx, regs, acc, __pc, __next_pc)
                            }
                            Err(_) => {
                                *acc = vm_core::Acc::EXCEPTION;
                                ctx.reload_code();
                                ctx.set_throw_pc(__pc);
                                loop_match::throw_ptr()
                            }
                        }
                    };
                )),
                _ => Err(syn::Error::new(
                    name.span(),
                    "`reenter!` takes `(pc)` or `(pc, result)`",
                )),
            },
            "call_enter" => match split_args(args).as_slice() {
                [result, pc] if !result.is_empty() && !pc.is_empty() => Ok(quote!(
                    return {
                        let __pc = #pc;
                        let __next_pc = __pc
                            + vm_core::Ops::<STRIDE>::base()
                            + STRIDE * const { bytecode::Opcode::#op.operands().len() };
                        loop_match::call_enter(#result, __pc, __next_pc, acc, ctx, roots)
                    };
                )),
                _ => Err(syn::Error::new(
                    name.span(),
                    "`call_enter!(result, pc)` takes two arguments",
                )),
            },
            "enter_frame" => match split_args(args).as_slice() {
                [code_ptr, _new_regs] if !code_ptr.is_empty() => Ok(quote!(
                    return {
                        *acc = vm_core::Acc::set(roots.undefined.get_value(ctx.heap()));
                        #code_ptr
                    };
                )),
                _ => Err(syn::Error::new(
                    name.span(),
                    "`enter_frame!(code_ptr, regs)` takes two arguments",
                )),
            },
            "throw_at" => {
                let pc = one_arg(name, args)?;
                Ok(quote!(
                    return {
                        ctx.set_throw_pc(#pc);
                        loop_match::throw_ptr()
                    };
                ))
            }
            "dispatch_frame" => Err(syn::Error::new(
                name.span(),
                "`dispatch_frame!` is only supported on the tail-call backend",
            )),
            _ => unreachable!("match_exit only yields known exit names"),
        }
    }
}

fn expand_match(op: &Ident, func: &syn::ItemFn, prefixed: bool) -> syn::Result<TokenStream2> {
    let (recv, _) = validate_sig(func)?;
    let name = &func.sig.ident;
    let match_name = if prefixed {
        format_ident!("match_{}", name)
    } else {
        name.clone()
    };
    let block = &func.block;
    let cold = func.attrs.iter().any(|a| a.path().is_ident("cold"))
        || name.to_string().starts_with("slow_");
    // Keep large handlers out of the shared dispatch frame.
    let no_inline = func.attrs.iter().any(|a| {
        a.path().is_ident("inline")
            && matches!(&a.meta, syn::Meta::List(list) if list.tokens.to_string() == "never")
    });
    let mut rw = MatchRewriter {
        op: op.clone(),
        recv: recv.to_string(),
        prefixed,
    };
    let body = rw.rewrite(quote!(#block));
    let attr = if cold {
        quote!(#[cold])
    } else if no_inline {
        quote!(#[inline(never)])
    } else {
        quote!(#[inline(always)])
    };
    let (float_param, float_local) = if cold {
        (quote!(mut float: f64,), quote!())
    } else {
        (quote!(), quote!(let mut float = f64::NAN;))
    };
    let host_pc = if func.sig.ident.to_string().starts_with("slow_") {
        quote!(ctx.state().set_host_pc(ip as usize - ctx.code_ptr() as usize);)
    } else {
        quote!()
    };
    Ok(quote! {
        #[rustfmt::skip]
        #[allow(unused_variables, unused_mut, clippy::not_unsafe_ptr_arg_deref)]
        #attr
        pub fn #match_name<'h, const STRIDE: usize>(
            ip: *const u8,
            regs: vm_core::Regs,
            acc: &mut vm_core::Acc,
            ctx: &mut vm_core::Ctx<'h>,
            roots: RootsArg<'h>,
            #float_param
        ) -> *const u8 {
            #[allow(unused_imports)]
            use crate::{RootsArg, loop_match, slow};
            #float_local
            #host_pc
            #body
        }
    })
}

fn match_method(
    tts: &[TokenTree],
    i: usize,
    recv: &str,
) -> Option<(Ident, Option<TokenStream2>, TokenStream2, Span, usize)> {
    let TokenTree::Ident(rcv) = &tts[i] else {
        return None;
    };
    if rcv != recv {
        return None;
    }
    if is_punct(tts.get(i.wrapping_sub(1)), '.') {
        return None;
    }
    let TokenTree::Punct(dot) = tts.get(i + 1)? else {
        return None;
    };
    if dot.as_char() != '.' {
        return None;
    }
    let TokenTree::Ident(method) = &tts.get(i + 2)? else {
        return None;
    };
    let method = method.clone();
    let mut j = i + 3;

    let mut turbo = None;
    if is_punct(tts.get(j), ':') && is_punct(tts.get(j + 1), ':') && is_punct(tts.get(j + 2), '<') {
        let mut depth = 1usize;
        j += 3;
        let start = j;
        loop {
            match tts.get(j)? {
                TokenTree::Punct(p) if p.as_char() == '<' => depth += 1,
                TokenTree::Punct(p) if p.as_char() == '>' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
            j += 1;
        }
        turbo = Some(tts[start..j].iter().cloned().collect());
        j += 1;
    }

    let TokenTree::Group(g) = tts.get(j)? else {
        return None;
    };
    if g.delimiter() != Delimiter::Parenthesis {
        return None;
    }
    Some((method, turbo, g.stream(), g.span(), j + 1))
}

fn is_punct(tt: Option<&TokenTree>, c: char) -> bool {
    matches!(tt, Some(TokenTree::Punct(p)) if p.as_char() == c)
}

fn match_exit(tts: &[TokenTree], i: usize) -> Option<(Ident, Span, TokenStream2, Span, usize)> {
    let TokenTree::Ident(name) = &tts[i] else {
        return None;
    };
    if !EXITS.contains(&name.to_string().as_str()) {
        return None;
    }
    if is_punct(tts.get(i.wrapping_sub(1)), '.') || is_punct(tts.get(i.wrapping_sub(1)), ':') {
        return None;
    }
    let TokenTree::Punct(bang) = tts.get(i + 1)? else {
        return None;
    };
    if bang.as_char() != '!' {
        return None;
    }
    let TokenTree::Group(g) = tts.get(i + 2)? else {
        return None;
    };
    if g.delimiter() != Delimiter::Parenthesis {
        return None;
    }
    Some((name.clone(), bang.span(), g.stream(), g.span(), i + 3))
}

/// Re-span `!` and args on an emitted macro call back to the source site.
fn respan_exit(ts: TokenStream2, bang: Span, group: Span) -> TokenStream2 {
    let mut out: Vec<TokenTree> = Vec::new();
    for (i, tt) in ts.into_iter().enumerate() {
        match (i, tt) {
            (1, TokenTree::Punct(p)) if p.as_char() == '!' => {
                let mut p = Punct::new('!', Spacing::Alone);
                p.set_span(bang);
                out.push(TokenTree::Punct(p));
            }
            (2, TokenTree::Group(g)) => {
                let mut g = Group::new(g.delimiter(), g.stream());
                g.set_span(group);
                out.push(TokenTree::Group(g));
            }
            (_, tt) => out.push(tt),
        }
    }
    out.into_iter().collect()
}

fn no_args(name: &Ident, args: &TokenStream2) -> syn::Result<()> {
    if args.is_empty() {
        Ok(())
    } else {
        Err(syn::Error::new(
            name.span(),
            format!("`{name}` takes no arguments"),
        ))
    }
}

fn one_arg(name: &Ident, args: TokenStream2) -> syn::Result<TokenStream2> {
    match split_args(args).as_slice() {
        [a] if !a.is_empty() => Ok(a.clone()),
        _ => Err(syn::Error::new(
            name.span(),
            format!("`{name}(..)` takes exactly one argument"),
        )),
    }
}

fn split_args(args: TokenStream2) -> Vec<TokenStream2> {
    let mut out = vec![];
    let mut cur = vec![];
    let mut depth = 0usize;
    for tt in args {
        match &tt {
            TokenTree::Punct(p) if p.as_char() == '<' => depth += 1,
            TokenTree::Punct(p) if p.as_char() == '>' => depth -= 1,
            TokenTree::Punct(p) if p.as_char() == ',' && depth == 0 => {
                out.push(cur.into_iter().collect());
                cur = vec![];
                continue;
            }
            _ => {}
        }
        cur.push(tt);
    }
    if !cur.is_empty() {
        out.push(cur.into_iter().collect());
    }
    out
}

fn reject_turbofish(name: &Ident, path: &TokenStream2) -> syn::Result<()> {
    let tts: Vec<TokenTree> = path.clone().into_iter().collect();
    if tts.windows(3).any(|w| {
        is_punct(Some(&w[0]), ':') && is_punct(Some(&w[1]), ':') && is_punct(Some(&w[2]), '<')
    }) {
        return Err(syn::Error::new(
            name.span(),
            "`tail!` appends `::<STRIDE>` itself; drop the turbofish",
        ));
    }
    Ok(())
}

fn const_arg(method: &Ident, turbo: Option<TokenStream2>) -> syn::Result<TokenTree> {
    let tts: Vec<TokenTree> = turbo.unwrap_or_default().into_iter().collect();
    match tts.as_slice() {
        [tt @ TokenTree::Literal(_)] => Ok(tt.clone()),
        _ => Err(syn::Error::new(
            method.span(),
            format!("`frame.{method}::<I>()` requires a const integer index"),
        )),
    }
}
