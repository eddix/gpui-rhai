#![cfg(any(feature = "gpui-adapter", feature = "gpui-adapter-fast"))]

use std::collections::BTreeMap;
use std::rc::Rc;

use gpui_rhai::{
    EmbeddedScriptSource, ModuleId, RestrictedModuleResolver, RuntimeEngine, UiNodeKind,
};
use rhai_jit_experiment::gpui::GrainScriptBackend;

const SOURCE: &str = r#"
    import "fixture/math" as math;
    fn helper(x) { x + 2 }
    fn view() { text(`${helper(40)} ${math::offset(40)}`) }
"#;

fn engine() -> RuntimeEngine {
    let mut engine = RuntimeEngine::new();
    let source = EmbeddedScriptSource::new(BTreeMap::from([(
        ModuleId::parse("fixture/math").unwrap(),
        "fn offset(x) { x + 3 }".to_owned(),
    )]));
    engine.set_module_resolver(
        RestrictedModuleResolver::from_source(&source)
            .unwrap()
            .with_grain(),
    );
    engine
}

#[test]
#[cfg(target_arch = "aarch64")]
fn gpui_named_entry_accelerates_local_and_imported_grain_calls() {
    use rhai_jit_experiment::adaptive::{AdaptiveFunctionTier, AdaptiveTierConfig};

    let mut engine = engine();
    let tier = AdaptiveFunctionTier::new(AdaptiveTierConfig {
        min_calls: 0,
        ..AdaptiveTierConfig::default()
    });
    engine.set_experimental_script_backend(Some(Rc::new(GrainScriptBackend::new(Some(
        tier.executor(),
    )))));
    let ui = engine
        .compile_self_contained_named("fixture/app.rhai", SOURCE)
        .unwrap();
    let node = engine.render(&ui).unwrap();
    assert!(matches!(node.kind(), UiNodeKind::Text { text } if text == "42 43"));
    for name in ["helper", "offset"] {
        assert!(
            tier.stats()
                .iter()
                .any(|entry| entry.name == name && entry.jit_calls == 1)
        );
    }

    engine.set_experimental_script_backend(None);
    let node = engine.render(&ui).unwrap();
    assert!(matches!(node.kind(), UiNodeKind::Text { text } if text == "42 43"));
    assert_eq!(
        tier.stats()
            .iter()
            .map(|entry| entry.jit_calls)
            .sum::<u64>(),
        2
    );
}

#[test]
fn gpui_can_opt_in_to_grain_without_a_native_tier() {
    let mut engine = engine();
    engine.set_experimental_script_backend(Some(Rc::new(GrainScriptBackend::default())));
    let ui = engine
        .compile_self_contained_named("fixture/app.rhai", SOURCE)
        .unwrap();
    let node = engine.render(&ui).unwrap();
    assert!(matches!(node.kind(), UiNodeKind::Text { text } if text == "42 43"));
}

#[test]
fn gpui_grain_entry_resolves_lexical_fn_pointers_and_closures() {
    const CALLBACK_SOURCE: &str = r#"
        fn desc(a, b) { if a > b { -1 } else if a < b { 1 } else { 0 } }
        fn view() {
            let items = [1, 3, 2];
            items.sort(Fn("desc"));
            let doubled = items.map(|v| v * 10);
            text(`${doubled[0]},${doubled[1]},${doubled[2]}`)
        }
    "#;
    let mut engine = RuntimeEngine::new();
    engine.set_experimental_script_backend(Some(Rc::new(GrainScriptBackend::default())));
    let ui = engine
        .compile_self_contained_named("fixture/callbacks.rhai", CALLBACK_SOURCE)
        .unwrap();
    let node = engine.render(&ui).unwrap();
    assert!(matches!(node.kind(), UiNodeKind::Text { text } if text == "30,20,10"));
}

#[test]
#[cfg(target_arch = "aarch64")]
fn gpui_adapter_accelerates_scalar_work_from_an_imported_component() {
    use rhai_jit_experiment::adaptive::{AdaptiveFunctionTier, AdaptiveTierConfig};

    const COMPONENT: &str = r#"
/* gpui-rhai
{
  "id": "components/jit_probe",
  "export": "JitProbe",
  "version": "0.1.0",
  "runtime_api": { "min_inclusive": 3, "max_exclusive": 4 },
  "dependencies": [],
  "capabilities": {}
}
*/
define_component(#{
    metadata: #{
        id: "components/jit_probe", "export": "JitProbe", version: "0.1.0",
        runtime_api: #{ min_inclusive: 3, max_exclusive: 4 },
        dependencies: [], capabilities: #{}
    },
    schema: #{
        props: #{ key: #{ schema: #{ type: "string" }, required: true, sensitive: false } },
        state: #{ fields: #{} }, events: #{}, slots: #{}, parts: []
    },
    render: Fn("render_JitProbe")
});
fn plus_one(value) { value + 1 }
fn JitProbe(props) { render_component("components/jit_probe", props) }
fn render_JitProbe(ctx, props) { text(`${plus_one(41)}`) }
"#;
    const ENTRY: &str = r#"
import "components/jit_probe" as probe;
fn view() { probe::JitProbe(#{ key: "probe" }) }
"#;

    let tier = AdaptiveFunctionTier::new(AdaptiveTierConfig {
        min_calls: 0,
        ..Default::default()
    });
    let mut engine = RuntimeEngine::new();
    engine.set_experimental_script_backend(Some(Rc::new(GrainScriptBackend::new(Some(
        tier.executor(),
    )))));
    engine.set_module_resolver(
        RestrictedModuleResolver::from_source(&EmbeddedScriptSource::new(BTreeMap::from([(
            ModuleId::parse("components/jit_probe").expect("valid module id"),
            COMPONENT.to_owned(),
        )])))
        .expect("resolver must build")
        .with_grain(),
    );
    let compiled = engine
        .compile_self_contained_named("ui/main.rhai", ENTRY)
        .expect("entry must compile");

    let first = engine.render(&compiled).expect("first render must run");
    let second = engine.render(&compiled).expect("second render must run");
    let stats = tier.stats();

    assert!(
        matches!(first.kind(), UiNodeKind::Text { text } if text == "42")
            && matches!(second.kind(), UiNodeKind::Text { text } if text == "42")
            && stats
                .iter()
                .any(|entry| entry.name == "plus_one" && entry.jit_calls > 0),
        "{stats:#?}"
    );
}
