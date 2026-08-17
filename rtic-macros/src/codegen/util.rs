use crate::analyze::Analysis;
use crate::codegen::bindings::interrupt_mod;
use crate::syntax::{ast::App, Context};
use core::sync::atomic::{AtomicUsize, Ordering};
use proc_macro2::{Span, TokenStream as TokenStream2};
use quote::quote;
use syn::{Attribute, Ident, PatType};

const RTIC_INTERNAL: &str = "__rtic_internal";

/// Mark a name as internal
pub fn mark_internal_name(name: &str) -> Ident {
    Ident::new(&format!("{RTIC_INTERNAL}_{name}"), Span::call_site())
}

/// Generate an internal identifier for tasks
pub fn internal_task_ident(task: &Ident, ident_name: &str) -> Ident {
    mark_internal_name(&format!("{task}_{ident_name}"))
}

fn link_section_index() -> usize {
    static INDEX: AtomicUsize = AtomicUsize::new(0);

    INDEX.fetch_add(1, Ordering::Relaxed)
}

/// Add `link_section` attribute
pub fn link_section_uninit() -> TokenStream2 {
    let section = format!(".uninit.rtic{}", link_section_index());

    quote!(#[link_section = #section])
}

/// Regroups the inputs of a task
///
/// `inputs` could be &[`input: Foo`] OR &[`mut x: i32`, `ref y: i64`]
pub fn regroup_inputs(
    inputs: &[PatType],
) -> (
    // args e.g. &[`_0`],  &[`_0: i32`, `_1: i64`]
    Vec<TokenStream2>,
    // tupled e.g. `_0`, `(_0, _1)`
    TokenStream2,
    // untupled e.g. &[`_0`], &[`_0`, `_1`]
    Vec<TokenStream2>,
    // ty e.g. `Foo`, `(i32, i64)`
    TokenStream2,
) {
    if inputs.len() == 1 {
        let ty = &inputs[0].ty;

        (
            vec![quote!(_0: #ty)],
            quote!(_0),
            vec![quote!(_0)],
            quote!(#ty),
        )
    } else {
        let mut args = vec![];
        let mut pats = vec![];
        let mut tys = vec![];

        for (i, input) in inputs.iter().enumerate() {
            let i = Ident::new(&format!("_{i}"), Span::call_site());
            let ty = &input.ty;

            args.push(quote!(#i: #ty));

            pats.push(quote!(#i));

            tys.push(quote!(#ty));
        }

        let tupled = {
            let pats = pats.clone();
            quote!((#(#pats,)*))
        };
        let ty = quote!((#(#tys,)*));
        (args, tupled, pats, ty)
    }
}

/// Get the ident for the name of the task
pub fn get_task_name(ctxt: Context, app: &App) -> Ident {
    let s = match ctxt {
        Context::Init => app.init.name.to_string(),
        Context::Idle => app
            .idle
            .as_ref()
            .expect("RTIC-ICE: unable to find idle name")
            .name
            .to_string(),
        Context::HardwareTask(ident) | Context::SoftwareTask(ident) => ident.to_string(),
    };

    Ident::new(&s, Span::call_site())
}

/// Generates a pre-reexport identifier for the "shared resources" struct
pub fn shared_resources_ident(ctxt: Context, app: &App) -> Ident {
    let mut s = match ctxt {
        Context::Init => app.init.name.to_string(),
        Context::Idle => app
            .idle
            .as_ref()
            .expect("RTIC-ICE: unable to find idle name")
            .name
            .to_string(),
        Context::HardwareTask(ident) | Context::SoftwareTask(ident) => ident.to_string(),
    };

    s.push_str("SharedResources");

    mark_internal_name(&s)
}

/// Generates a pre-reexport identifier for the "local resources" struct
pub fn local_resources_ident(ctxt: Context, app: &App) -> Ident {
    let mut s = match ctxt {
        Context::Init => app.init.name.to_string(),
        Context::Idle => app
            .idle
            .as_ref()
            .expect("RTIC-ICE: unable to find idle name")
            .name
            .to_string(),
        Context::HardwareTask(ident) | Context::SoftwareTask(ident) => ident.to_string(),
    };

    s.push_str("LocalResources");

    mark_internal_name(&s)
}

/// Suffixed identifier
pub fn suffixed(name: &str) -> Ident {
    let span = Span::call_site();
    Ident::new(name, span)
}

pub fn static_shared_resource_ident(name: &Ident) -> Ident {
    mark_internal_name(&format!("shared_resource_{name}"))
}

pub fn static_local_resource_ident(name: &Ident) -> Ident {
    mark_internal_name(&format!("local_resource_{name}"))
}

pub fn declared_static_local_resource_ident(name: &Ident, task_name: &Ident) -> Ident {
    mark_internal_name(&format!("local_{task_name}_{name}"))
}

pub fn need_to_lock_ident(name: &Ident) -> Ident {
    Ident::new(&format!("{name}_that_needs_to_be_locked"), name.span())
}

pub fn zero_prio_dispatcher_ident() -> Ident {
    Ident::new("__rtic_internal_async_0_prio_dispatcher", Span::call_site())
}

/// The name to get better RT flag errors
pub fn rt_err_ident() -> Ident {
    Ident::new(
        "you_must_enable_the_rt_feature_for_the_pac_in_your_cargo_toml",
        Span::call_site(),
    )
}

/// The statement that pends the dispatcher for `priority`.
///
/// Empty at priority zero, whose dispatcher is a loop in `main` with no interrupt behind it.
pub fn pend_stmt(app: &App, analysis: &Analysis, priority: u8) -> TokenStream2 {
    if priority == 0 {
        return quote!();
    }

    let int_mod = interrupt_mod(app);
    let interrupt = &analysis.interrupts.get(&priority).expect("UNREACHABLE").0;

    quote!(rtic::export::pend(#int_mod::#interrupt);)
}

/// Declares the `static` holding a task's executor.
///
/// The future's type cannot be written down, so the storage is declared as bytes of the right size
/// and alignment. [`executor_expr`] is the matching accessor and has to be used with this.
pub fn executor_decl(name: &Ident, cfgs: &[Attribute], pend: &TokenStream2) -> TokenStream2 {
    let exec_name = internal_task_ident(name, "EXEC");
    let pend_name = internal_task_ident(name, "PEND");
    let desc_name = internal_task_ident(name, "DESC");

    // The descriptor stores this as a `fn()`, so it has to be an item rather than the statement
    // the spawn path uses.
    let pend_fn = quote!(
        #(#cfgs)*
        #[allow(non_snake_case)]
        fn #pend_name() { #pend }
    );

    // What the task's wakers point at. Immutable, so it costs `.rodata` rather than `.data`,
    // and keeping it out of the executor leaves every byte of that zero and so in `.bss`.
    let desc = quote!(
        #(#cfgs)*
        #[allow(non_upper_case_globals)]
        static #desc_name: rtic::export::executor::ExecDesc = unsafe {
            rtic::export::executor::ExecDesc::new(
                rtic::export::executor::holder_state_ptr(&#exec_name),
                #pend_name,
            )
        };
    );

    quote!(
        #pend_fn

        #(#cfgs)*
        #[allow(non_upper_case_globals)]
        static #exec_name: rtic::export::executor::ExecutorHolder<
            { rtic::export::executor::exec_size::<_, _, _>(#name) },
            { rtic::export::executor::exec_align::<_, _, _>(#name) },
        > = unsafe {
            ::core::mem::transmute(rtic::export::executor::exec_new::<_, _, _>(#name))
        };

        #desc
    )
}

/// An expression for `&'static ExecDesc`, the thing a task's wakers point at.
pub fn executor_desc_expr(name: &Ident) -> TokenStream2 {
    let desc_name = internal_task_ident(name, "DESC");

    quote!((&#desc_name))
}

/// An expression for `&'static AsyncTaskExecutor<_>`, to pair with [`executor_decl`].
///
/// Only sound where [`executor_decl`] emitted the matching declaration for the same task.
pub fn executor_expr(name: &Ident) -> TokenStream2 {
    let exec_name = internal_task_ident(name, "EXEC");

    // Parenthesized: this is used as the receiver of a method call, and `&EXEC.poll()` would
    // borrow the call's result rather than the executor.
    quote!((rtic::export::executor::exec_from_holder(#name, &#exec_name)))
}
