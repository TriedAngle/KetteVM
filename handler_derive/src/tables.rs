//! Dispatch-table generators for the interpreter backends.

use proc_macro::TokenStream;
use quote::{format_ident, quote};
use syn::{
    Ident, Path, Token, parse::Parse, parse::ParseStream, parse_macro_input, punctuated::Punctuated,
};

struct OpcodeEntry {
    reload_regs: bool,
    op: Ident,
    func: Ident,
}

impl Parse for OpcodeEntry {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let mut reload_regs = false;
        if input.peek(Ident) {
            let fork = input.fork();
            let kw: Ident = fork.parse()?;
            if kw == "regs" {
                let _: Ident = input.parse()?;
                reload_regs = true;
            }
        }
        let op: Ident = input.parse()?;
        input.parse::<Token![=>]>()?;
        let func: Ident = input.parse()?;
        Ok(Self {
            reload_regs,
            op,
            func,
        })
    }
}

struct TableInput {
    wide: Option<Path>,
    ret: Path,
    entries: Punctuated<OpcodeEntry, Token![,]>,
}

impl Parse for TableInput {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let mut wide = None;
        if input.peek(Ident) {
            let fork = input.fork();
            let kw: Ident = fork.parse()?;
            if kw == "wide" {
                let _: Ident = input.parse()?;
                input.parse::<Token![=>]>()?;
                wide = Some(input.parse()?);
                input.parse::<Token![,]>()?;
            }
        }
        let kw: Ident = input.parse()?;
        if kw != "ret" {
            return Err(syn::Error::new(kw.span(), "expected `ret => <path>;`"));
        }
        input.parse::<Token![=>]>()?;
        let ret: Path = input.parse()?;
        input.parse::<Token![;]>()?;
        let entries = Punctuated::<OpcodeEntry, Token![,]>::parse_terminated(input)?;
        Ok(Self { wide, ret, entries })
    }
}

pub fn tail_call_table(input: TokenStream) -> TokenStream {
    let TableInput { wide, ret, entries } = parse_macro_input!(input as TableInput);
    let wide = wide.expect("tail_call_table requires `wide => <path>,`");
    let narrow = entries.iter().map(|e| {
        let op = &e.op;
        let func = &e.func;
        quote!(t[Opcode::#op as usize] = handler::#func::<1> as Handler;)
    });
    let wide_arms = entries.iter().map(|e| {
        let op = &e.op;
        let func = &e.func;
        quote!(t[Opcode::#op as usize] = handler::#func::<2> as Handler;)
    });
    quote! {
        #[rustfmt::skip]
        const fn __tail_call_narrow() -> [Handler; 256] {
            let mut t = [op_trap::<1> as Handler; 256];
            t[Opcode::Wide as usize] = #wide::<1> as Handler;
            t[Opcode::Return as usize] = #ret::<1> as Handler;
            #(#narrow)*
            t
        }

        #[rustfmt::skip]
        const fn __tail_call_wide() -> [Handler; 256] {
            let mut t = [op_trap::<2> as Handler; 256];
            t[Opcode::Wide as usize] = #wide::<2> as Handler;
            t[Opcode::Return as usize] = #ret::<2> as Handler;
            #(#wide_arms)*
            t
        }
    }
    .into()
}

pub fn loop_call_table(input: TokenStream) -> TokenStream {
    let TableInput { wide, ret, entries } = parse_macro_input!(input as TableInput);
    let wide = wide.expect("loop_call_table requires `wide => <path>,`");
    let narrow = entries.iter().map(|e| {
        let op = &e.op;
        let func = format_ident!("match_{}", e.func);
        quote!(t[Opcode::#op as usize] = handler::#func::<1> as DebugHandler;)
    });
    let wide_arms = entries.iter().map(|e| {
        let op = &e.op;
        let func = format_ident!("match_{}", e.func);
        quote!(t[Opcode::#op as usize] = handler::#func::<2> as DebugHandler;)
    });
    quote! {
        #[rustfmt::skip]
        const fn __loop_call_narrow() -> [DebugHandler; 256] {
            let mut t = [debug_trap::<1> as DebugHandler; 256];
            t[Opcode::Wide as usize] = #wide::<1> as DebugHandler;
            t[Opcode::Return as usize] = #ret::<1> as DebugHandler;
            #(#narrow)*
            t
        }

        #[rustfmt::skip]
        const fn __loop_call_wide() -> [DebugHandler; 256] {
            let mut t = [debug_trap::<2> as DebugHandler; 256];
            t[Opcode::Wide as usize] = #wide::<2> as DebugHandler;
            t[Opcode::Return as usize] = #ret::<2> as DebugHandler;
            #(#wide_arms)*
            t
        }

        static NARROW: [DebugHandler; 256] = __loop_call_narrow();
        static WIDE: [DebugHandler; 256] = __loop_call_wide();
    }
    .into()
}

pub fn match_step(input: TokenStream) -> TokenStream {
    let TableInput { ret, entries, .. } = parse_macro_input!(input as TableInput);
    let arms = entries.iter().map(|e| {
        let op = &e.op;
        let func = format_ident!("match_{}", e.func);
        if e.reload_regs {
            quote! {
                Opcode::#op => {
                    let next = handler::#func::<STRIDE>(*ip, *regs, acc, ctx, roots);
                    *regs = ctx.regs();
                    *frame_base = ctx.frame_base();
                    next
                }
            }
        } else {
            quote!(Opcode::#op => handler::#func::<STRIDE>(*ip, *regs, acc, ctx, roots),)
        }
    });
    quote! {
        #[inline(always)]
        fn step<'h, const STRIDE: usize>(
            ctx: &mut Ctx<'h>,
            ip: &mut *const u8,
            regs: &mut Regs,
            acc: &mut Acc,
            frame_base: &mut usize,
            roots: RootsArg<'h>,
        ) {
            let op = unsafe {
                Opcode::from_byte_unchecked(*(*ip).add(if STRIDE == 2 { 1 } else { 0 }))
            };
            *ip = match op {
                Opcode::Wide => {
                    step::<2>(ctx, ip, regs, acc, frame_base, roots);
                    *ip
                }
                Opcode::Return => {
                    let next = #ret::<STRIDE>(*ip, *regs, acc, ctx, roots);
                    *regs = ctx.regs();
                    *frame_base = ctx.frame_base();
                    next
                }
                #(#arms)*
            };
        }
    }
    .into()
}
