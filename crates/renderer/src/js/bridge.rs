use std::cell::RefCell;
use std::rc::Rc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use rquickjs::{
    CompiledScript, Context, Ctx, Exception, Function, Object, Persistent, Result, Runtime, Value,
    context::EvalOptions, object::Accessor, prelude::Func,
};

use super::World;
use super::bindings::world;
use super::blob::ShimBlob;

pub(crate) fn prepare(runtime: &Runtime, world: &Rc<RefCell<World>>) -> Result<()> {
    let registry = world.borrow().registry();
    if registry.borrow().private_slots.is_none() {
        let context = Context::full(runtime)?;
        let factory = context.with(|ctx| {
            let factory: Function = ctx.eval(include_str!("scripts/private_state.js"))?;
            Ok::<_, rquickjs::Error>(Persistent::save(&ctx, factory))
        })?;
        registry.borrow_mut().private_slots = Some(super::world::PrivateSlots {
            factory,
            realms: std::collections::HashSet::new(),
        });
    }
    Ok(())
}

pub(crate) fn install(ctx: &Ctx<'_>, world: &Rc<RefCell<World>>) -> Result<()> {
    let bridge = Object::new(ctx.clone())?;
    bridge.set_prototype(None)?;
    let registry = world.borrow().registry();
    let saved_slots = registry
        .borrow()
        .private_slots
        .as_ref()
        .map(|slots| slots.factory.clone());
    let slots = saved_slots
        .ok_or_else(|| Exception::throw_internal(ctx, "private slot service is not initialized"))?
        .restore(ctx)?;
    bridge.set("slots", slots)?;
    let reflect: Object = ctx.globals().get("Reflect")?;
    bridge.set("apply", reflect.get::<_, Function>("apply")?)?;
    let json: Object = ctx.globals().get("JSON")?;
    bridge.set("stringify", json.get::<_, Function>("stringify")?)?;
    let function: Object = ctx.globals().get("Function")?;
    bridge.set("__tb_function", function)?;
    let table = Object::new(ctx.clone())?;
    table.set_prototype(None)?;
    bridge.set("__tb_handles", table)?;
    bridge.set(
        "evaluatePage",
        crate::js::host_fn::function(ctx, 1, wrap_evaluate_page)?,
    )?;
    let isolated_world = Rc::clone(world);
    bridge.set(
        "__tb_mint",
        Func::from(move || isolated_world.borrow().scoped_handle(mint_handle())),
    )?;
    let secure_context = world.borrow().is_secure_context();
    bridge.set("__tbSecureContext", secure_context)?;
    let cross_origin_isolated = world.borrow().is_cross_origin_isolated();
    bridge.set("__tbCrossOriginIsolated", cross_origin_isolated)?;
    // https://w3c.github.io/hr-time/#dfn-current-high-resolution-time
    bridge.set(
        "__tbPerformanceNow",
        crate::js::host_fn::function(ctx, 0, wrap_performance_now)?,
    )?;
    // https://w3c.github.io/hr-time/#dfn-time-origin
    bridge.set(
        "__tbWallNow",
        crate::js::host_fn::function(ctx, 0, wrap_wall_now)?,
    )?;
    bridge.set(
        "__tbClockIsManual",
        world.borrow().runtime.clock.is_manual(),
    )?;
    // https://cookiestore.spec.whatwg.org/#dom-cookiestore-get
    let opaque_origin = matches!(world.borrow().doc().origin, url::Origin::Opaque(_));
    bridge.set("__tbOpaqueOrigin", opaque_origin)?;
    let install = compiled_bridge_install(ctx)?;
    let install: Function = ctx.eval_compiled(install)?;
    install.call::<_, ()>((bridge.clone(),))?;
    if let Some(slots) = &mut registry.borrow_mut().private_slots {
        slots.realms.insert(ctx.as_raw().as_ptr() as usize);
    }
    world.borrow_mut().bridge = Some(Persistent::save(ctx, bridge));
    // https://html.spec.whatwg.org/multipage/webappapis.html#dom-issecurecontext
    ctx.globals().prop(
        "isSecureContext",
        Accessor::new_get(move || secure_context)
            .enumerable()
            .configurable(),
    )?;
    // https://html.spec.whatwg.org/multipage/webappapis.html#dom-crossoriginisolated
    ctx.globals().prop(
        "crossOriginIsolated",
        Accessor::new_get(move || cross_origin_isolated)
            .enumerable()
            .configurable(),
    )?;
    Ok(())
}

static NEXT_HANDLE: AtomicU64 = AtomicU64::new(1);

// https://w3c.github.io/hr-time/#dom-performance-now
fn performance_now(ctx: Ctx<'_>) -> f64 {
    world(&ctx).map_or(0.0, |world| world.borrow().hr_now())
}

crate::js::host_fn::host_fn!(wrap_performance_now = performance_now(ctx) -> f64);

// https://w3c.github.io/hr-time/#dfn-time-origin
fn wall_now(ctx: Ctx<'_>) -> f64 {
    world(&ctx).map_or(0.0, |world| {
        world
            .borrow()
            .runtime
            .clock
            .now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |elapsed| elapsed.as_secs_f64() * 1000.0)
    })
}

crate::js::host_fn::host_fn!(wrap_wall_now = wall_now(ctx) -> f64);

pub(crate) fn mint_handle() -> String {
    let id = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);
    format!("h{id}")
}

pub(crate) fn release(ctx: &Ctx<'_>, world: &Rc<RefCell<World>>) {
    let registry = world.borrow().registry();
    let mut registry = registry.borrow_mut();
    if let Some(slots) = &mut registry.private_slots {
        slots.realms.remove(&(ctx.as_raw().as_ptr() as usize));
        if slots.realms.is_empty() {
            registry.private_slots = None;
        }
    }
}

pub(crate) fn object<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
    world(ctx)?
        .borrow()
        .bridge
        .clone()
        .ok_or_else(|| Exception::throw_internal(ctx, "realm bridge is not initialized"))?
        .restore(ctx)
}

// https://webidl.spec.whatwg.org/#abstract-opdef-converttoint
#[must_use]
pub(crate) fn enforce_range_u32(value: f64) -> Option<u32> {
    let value = enforce_range(value, 4_294_967_295.0)?;
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the guard admits exactly the integers 0..=u32::MAX"
    )]
    Some(value as u32)
}

// https://webidl.spec.whatwg.org/#abstract-opdef-converttoint
#[must_use]
pub(crate) fn enforce_range_u64(value: f64) -> Option<u64> {
    let value = enforce_range(value, U64_MAX_EXACT)?;
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the guard admits exactly the integers 0..=u64::MAX"
    )]
    Some(value as u64)
}

const U64_MAX_EXACT: f64 = 1.844_674_407_370_955e19;

fn enforce_range(value: f64, max: f64) -> Option<f64> {
    if !value.is_finite() {
        return None;
    }
    let value = value.trunc();
    (value >= 0.0 && value <= max).then_some(value)
}

// https://tc39.es/ecma262/#sec-number.max_safe_integer
#[must_use]
pub(crate) fn js_number(id: u64) -> f64 {
    const MAX_EXACT: u64 = (1 << 53) - 1;

    if id > MAX_EXACT {
        return f64::NAN;
    }
    #[expect(
        clippy::cast_precision_loss,
        reason = "the guard admits only the integers a f64 holds exactly"
    )]
    let number = id as f64;
    number
}

#[must_use]
pub(crate) fn frame_id(value: f64) -> Option<crate::protocol::FrameId> {
    enforce_range_u64(value).map(crate::protocol::FrameId::new)
}

fn compiled_bridge_install(ctx: &Ctx<'_>) -> Result<&'static CompiledScript> {
    static CACHE: OnceLock<CompiledScript> = OnceLock::new();
    if let Some(cached) = CACHE.get() {
        return Ok(cached);
    }
    let source = format!(
        "(function(host) {{ 'use strict';\n{}\n{}\n}})",
        include_str!("scripts/primordials.js"),
        include_str!("scripts/remote_object.js")
    );
    let mut options = EvalOptions::default();
    options.filename = Some(ENGINE_FILENAME.into());
    let compiled = ctx.compile_script(source, options)?;
    Ok(CACHE.get_or_init(|| compiled))
}

pub(crate) fn evaluate_shim(ctx: &Ctx<'_>, shim: &'static ShimBlob) -> Result<()> {
    let primordials = include_str!("scripts/primordials.js");
    let bindings = include_str!("scripts/bindings.js");
    // https://w3c.github.io/webappsec-csp/#create-violation-for-global
    let compiled = shim.compiled(
        ctx,
        |source| {
            format!("(function(host) {{ 'use strict';\n{primordials}\n{bindings}\n{source}\n}})")
        },
        ENGINE_FILENAME,
    )?;
    let initializer: Function = ctx.eval_compiled(compiled)?;
    initializer.call((object(ctx)?,))
}

pub(crate) const ENGINE_FILENAME: &str = "tinybrowser-shim";

pub(crate) fn evaluate_page(ctx: Ctx<'_>, source: String) -> Result<Value<'_>> {
    let mut options = EvalOptions::default();
    options.strict = false;
    ctx.eval_with_options(source, options)
}

#[cfg(test)]
mod tests {
    use super::{enforce_range_u32, enforce_range_u64, js_number};

    #[test]
    fn an_id_number_follows_the_webidl_enforce_range_algorithm() {
        assert_eq!(enforce_range_u32(0.0), Some(0));
        assert_eq!(enforce_range_u32(7.9), Some(7), "truncated toward zero");
        assert_eq!(enforce_range_u32(4_294_967_295.0), Some(u32::MAX));
        assert_eq!(
            enforce_range_u32(4_294_967_296.0),
            None,
            "2^32 is not a `unsigned long`"
        );
        assert_eq!(enforce_range_u32(-0.5), Some(0), "-0 is the integer zero");
        for rejected in [-1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(enforce_range_u32(rejected), None, "{rejected}");
        }

        assert_eq!(enforce_range_u64(0.0), Some(0));
        assert_eq!(
            enforce_range_u64(9_007_199_254_740_991.0),
            Some(9_007_199_254_740_991)
        );
        assert_eq!(
            enforce_range_u64(super::U64_MAX_EXACT * 2.0),
            None,
            "2^64 is not an `unsigned long long`"
        );
        assert_eq!(enforce_range_u64(-1.0), None);
        assert_eq!(enforce_range_u64(f64::NAN), None);
    }

    #[test]
    fn a_js_number_holds_an_id_only_while_it_is_exact() {
        assert_eq!(js_number(0), 0.0);
        assert_eq!(js_number(7), 7.0);
        assert_eq!(js_number((1 << 53) - 1), 9_007_199_254_740_991.0);
        assert!(
            js_number(1 << 53).is_nan(),
            "an id past 2^53 - 1 has no exact number form"
        );
    }
}

crate::js::host_fn::host_fn!(wrap_evaluate_page = evaluate_page(ctx, source: String) -> try Value<'js>);
