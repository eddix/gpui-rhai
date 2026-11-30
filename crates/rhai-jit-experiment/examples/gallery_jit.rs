//! Launch or benchmark the bundled Gallery on the opt-in Grain bytecode VM and native `AArch64` JIT tier.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::env;
use std::process::ExitCode;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui_rhai::gpui::prelude::*;
use gpui_rhai::gpui::{App, Bounds, Context, Window, WindowBounds, WindowOptions, px, size};
use gpui_rhai::{
    AutomationCommand, ExecutionOperation, MotionPreference, ScriptView, ScriptViewConfig,
    ScriptViewHandle, ScriptViewHost, UiValue, install,
};
use gpui_rhai_cli::acceptance::{
    AcceptanceLaunch, CommitObserver, run_with_observer, view as gallery_view,
};
#[cfg(target_arch = "aarch64")]
use rhai_jit_experiment::adaptive::{AdaptiveFunctionTier, AdaptiveTierConfig};
use rhai_jit_experiment::gpui::GrainScriptBackend;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ExecutionMode {
    GrainJit,
    GrainOnly,
    Ast,
}

impl ExecutionMode {
    const fn label(self) -> &'static str {
        match self {
            Self::GrainJit => "grain+jit",
            Self::GrainOnly => "grain-vm",
            Self::Ast => "ast",
        }
    }
}

struct Options {
    launch: AcceptanceLaunch,
    mode: ExecutionMode,
    grain_modules: bool,
    min_calls: u64,
    trace: bool,
    bench_iterations: Option<usize>,
    help: bool,
}

impl Default for Options {
    fn default() -> Self {
        #[cfg(target_arch = "aarch64")]
        let default_min_calls = AdaptiveTierConfig::default().min_calls;
        #[cfg(not(target_arch = "aarch64"))]
        let default_min_calls = 32;

        Self {
            launch: AcceptanceLaunch::default(),
            mode: if cfg!(target_arch = "aarch64") {
                ExecutionMode::GrainJit
            } else {
                ExecutionMode::GrainOnly
            },
            grain_modules: true,
            min_calls: default_min_calls,
            trace: env::var("GPUI_RHAI_GALLERY_TRACE")
                .is_ok_and(|value| value == "1" || value.eq_ignore_ascii_case("true")),
            bench_iterations: None,
            help: false,
        }
    }
}

fn usage() -> &'static str {
    "Usage: gallery_jit [OPTIONS]\n\
     \n\
     Options:\n\
       --page <id>            Initial Gallery page id (default: button)\n\
       --theme <slug>         Bundled theme slug (default: modern-dark)\n\
       --density <name>       comfortable | compact (default: comfortable)\n\
       --locale <name>        en | zh-CN | ar (default: en)\n\
       --motion <name>        normal | reduced | none (default: normal)\n\
       --min-calls <N>        Native JIT promotion threshold (default: 32)\n\
       --grain-only           Run Grain bytecode VM without native AArch64 tier\n\
       --entry-only           Run Grain on entry script only (leave imported modules on AST)\n\
       --ast                  Run standard Rhai AST interpreter (A/B baseline)\n\
       --trace                Print per-commit Rhai, GPUI render, and JIT telemetry to stderr\n\
       --bench [N]            Run scripted Gallery benchmark for N iterations (default: 5) and exit\n\
       -h, --help             Print this help message"
}

fn parse_motion(value: &str) -> Result<MotionPreference, String> {
    match value {
        "normal" => Ok(MotionPreference::Normal),
        "reduced" => Ok(MotionPreference::Reduced),
        "none" => Ok(MotionPreference::None),
        _ => Err(format!(
            "unknown --motion `{value}` (expected normal, reduced, or none)"
        )),
    }
}

fn next_value(args: &mut impl Iterator<Item = String>, flag: &str) -> Result<String, String> {
    args.next()
        .ok_or_else(|| format!("missing value for `{flag}`"))
}

fn parse_args() -> Result<Options, String> {
    let mut options = Options::default();
    let mut args = env::args().skip(1).peekable();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                options.help = true;
                return Ok(options);
            }
            "--page" => options.launch.page = next_value(&mut args, "--page")?,
            "--theme" => options.launch.theme = next_value(&mut args, "--theme")?,
            "--density" => options.launch.density = next_value(&mut args, "--density")?,
            "--locale" => options.launch.locale = next_value(&mut args, "--locale")?,
            "--motion" => {
                options.launch.motion = parse_motion(&next_value(&mut args, "--motion")?)?;
            }
            "--min-calls" => {
                let raw = next_value(&mut args, "--min-calls")?;
                options.min_calls = raw
                    .parse::<u64>()
                    .map_err(|err| format!("invalid --min-calls `{raw}`: {err}"))?;
            }
            "--grain-only" => options.mode = ExecutionMode::GrainOnly,
            "--entry-only" => options.grain_modules = false,
            "--ast" => options.mode = ExecutionMode::Ast,
            "--trace" => options.trace = true,
            "--bench" => {
                let count = match args.peek() {
                    Some(next) if !next.starts_with('-') => {
                        let raw = args.next().expect("peeked arg");
                        raw.parse::<usize>()
                            .map_err(|err| format!("invalid --bench `{raw}`: {err}"))?
                    }
                    _ => 5,
                };
                if count == 0 {
                    return Err("--bench iterations must be at least 1".to_owned());
                }
                options.bench_iterations = Some(count);
            }
            _ => return Err(format!("unknown argument `{arg}`\n\n{}", usage())),
        }
    }
    Ok(options)
}

fn millis(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

fn format_phases(phases: &[(&'static str, Duration)]) -> String {
    if phases.is_empty() {
        return "-".to_owned();
    }
    phases
        .iter()
        .map(|(name, duration)| format!("{name}={:.2}ms", millis(*duration)))
        .collect::<Vec<_>>()
        .join(",")
}

#[cfg(target_arch = "aarch64")]
fn print_jit_report(tier: &AdaptiveFunctionTier) {
    let summary = tier.summary();
    let stats = tier.stats();
    let total_calls: u64 = stats.iter().map(|entry| entry.jit_calls).sum();
    eprintln!(
        "gallery_jit: jit specializations={} compile_attempts={} allocated_code_bytes={} evictions={} total_jit_calls={total_calls}",
        summary.specializations,
        summary.compile_attempts,
        summary.allocated_code_bytes,
        summary.evictions,
    );
    for entry in stats.into_iter().take(15) {
        eprintln!(
            "  jit fn {}({}) compiled={} attempted={} jit_calls={}",
            entry.name,
            entry.argument_types.join(", "),
            entry.compiled,
            entry.compile_attempted,
            entry.jit_calls,
        );
    }
}

fn log_commit_telemetry(
    view: &ScriptViewHandle,
    cx: &mut App,
    #[cfg(target_arch = "aarch64")] tier: Option<&AdaptiveFunctionTier>,
) {
    let rev = view.committed_revision(cx).unwrap_or(0);
    let perf = view.take_performance_snapshot(cx).ok();
    let stats = view.take_render_statistics(cx).ok();

    let (rhai_ms, rhai_ops, rhai_renders, top_timings) = if let Some(snapshot) = perf {
        let total_ms: f64 = snapshot
            .timings
            .iter()
            .map(|timing| millis(timing.duration))
            .sum();
        let total_ops: u64 = snapshot
            .timings
            .iter()
            .map(|timing| timing.operations)
            .sum();
        let renders = snapshot
            .timings
            .iter()
            .filter(|timing| timing.operation == ExecutionOperation::Render)
            .count();
        let mut by_source: Vec<_> = snapshot
            .timings
            .iter()
            .filter(|timing| timing.duration >= Duration::from_micros(500) || timing.operations > 0)
            .map(|timing| {
                (
                    timing.duration,
                    format!(
                        "{:?}:{}:{:.2}ms/{}ops",
                        timing.operation,
                        timing.source,
                        millis(timing.duration),
                        timing.operations
                    ),
                )
            })
            .collect();
        by_source.sort_by_key(|entry| std::cmp::Reverse(entry.0));
        let top = by_source
            .into_iter()
            .take(4)
            .map(|(_, label)| label)
            .collect::<Vec<_>>()
            .join(", ");
        (total_ms, total_ops, renders, top)
    } else {
        (0.0, 0, 0, String::new())
    };

    let render_summary = if let Some(render) = stats {
        format!(
            "host={:.2}ms({}f) build={:.2}ms poll={:.2}ms commits={} nodes={} islands={}/{}/{} phases=[{}]",
            millis(render.host_render_time),
            render.host_renders,
            millis(render.build_time),
            millis(render.poll_time),
            render.commits,
            render.retained_nodes,
            render.island_hits,
            render.island_misses,
            render.island_uncached,
            format_phases(&render.commit_phases),
        )
    } else {
        "render_stats=unavailable".to_owned()
    };

    #[cfg(target_arch = "aarch64")]
    let jit_summary = tier.map_or_else(String::new, |tier| {
        let summary = tier.summary();
        let calls: u64 = tier.stats().iter().map(|entry| entry.jit_calls).sum();
        format!(
            " jit=specs:{}/attempts:{}/calls:{calls}",
            summary.specializations, summary.compile_attempts
        )
    });
    #[cfg(not(target_arch = "aarch64"))]
    let jit_summary = String::new();

    eprintln!(
        "[trace rev={rev}] rhai={rhai_ms:.2}ms ({rhai_ops} ops, {rhai_renders} renders) {render_summary}{jit_summary}"
    );
    if !top_timings.is_empty() {
        eprintln!("  top: {top_timings}");
    }
}

fn configure_view(
    view: ScriptView,
    options: &Options,
    #[cfg(target_arch = "aarch64")] tier: Option<&AdaptiveFunctionTier>,
) -> ScriptView {
    match options.mode {
        ExecutionMode::Ast => view,
        ExecutionMode::GrainOnly => view
            .experimental_script_backend(Rc::new(GrainScriptBackend::new(None)))
            .grain_modules(options.grain_modules),
        ExecutionMode::GrainJit => {
            #[cfg(target_arch = "aarch64")]
            let executor = tier.map(AdaptiveFunctionTier::executor);
            #[cfg(not(target_arch = "aarch64"))]
            let executor = None;

            view.experimental_script_backend(Rc::new(GrainScriptBackend::new(executor)))
                .grain_modules(options.grain_modules)
        }
    }
}

struct BenchRoot {
    host: ScriptViewHost,
    view: Option<ScriptViewHandle>,
}

impl Render for BenchRoot {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        match self.view.as_ref().map(ScriptViewHandle::element) {
            Some(Ok(element)) => self.host.container(element),
            Some(Err(error)) => self
                .host
                .container(gpui_rhai::gpui::div().child(error.to_string())),
            None => self.host.container(gpui_rhai::gpui::div()),
        }
    }
}

#[derive(Default)]
struct BenchSample {
    rhai_ms: f64,
    rhai_ops: u64,
    rhai_renders: usize,
    host_render_ms: f64,
    build_ms: f64,
    poll_ms: f64,
    retained_nodes: usize,
    island_hits: u64,
    island_misses: u64,
    island_uncached: u64,
    commit_phases: BTreeMap<&'static str, f64>,
}

fn percentile(mut values: Vec<f64>, quantile: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_by(f64::total_cmp);
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    let index = (((values.len() - 1) as f64) * quantile).round() as usize;
    values[index.min(values.len() - 1)]
}

fn print_bench_table(results: &[(&'static str, Vec<BenchSample>)]) {
    eprintln!(
        "{:<24} {:>16} {:>10} {:>7} {:>10} {:>10} {:>10} {:>9}",
        "scenario",
        "rhai p50/p95 ms",
        "ops p50",
        "renders",
        "host ms",
        "build ms",
        "poll ms",
        "islands"
    );
    for (name, samples) in results {
        let rhai50 = percentile(samples.iter().map(|s| s.rhai_ms).collect(), 0.5);
        let rhai95 = percentile(samples.iter().map(|s| s.rhai_ms).collect(), 0.95);
        #[allow(clippy::cast_precision_loss)]
        let ops50 = percentile(samples.iter().map(|s| s.rhai_ops as f64).collect(), 0.5);
        let max_renders = samples.iter().map(|s| s.rhai_renders).max().unwrap_or(0);
        let host50 = percentile(samples.iter().map(|s| s.host_render_ms).collect(), 0.5);
        let build50 = percentile(samples.iter().map(|s| s.build_ms).collect(), 0.5);
        let poll50 = percentile(samples.iter().map(|s| s.poll_ms).collect(), 0.5);
        let hits: u64 = samples.iter().map(|s| s.island_hits).sum();
        let misses: u64 = samples.iter().map(|s| s.island_misses).sum();
        let uncached: u64 = samples.iter().map(|s| s.island_uncached).sum();
        eprintln!(
            "{name:<24} {rhai50:>7.2} / {rhai95:>6.2} {ops50:>10.0} {max_renders:>7} {host50:>10.2} {build50:>10.2} {poll50:>10.2} {hits}/{misses}/{uncached}"
        );
    }
    let mut phase_totals: BTreeMap<&'static str, f64> = BTreeMap::new();
    let mut last_nodes = 0usize;
    for (_, samples) in results {
        for sample in samples {
            last_nodes = sample.retained_nodes;
            for (phase, ms) in &sample.commit_phases {
                *phase_totals.entry(phase).or_insert(0.0) += *ms;
            }
        }
    }
    let phases_text = phase_totals
        .iter()
        .map(|(phase, ms)| format!("{phase}={ms:.2}ms"))
        .collect::<Vec<_>>()
        .join(", ");
    eprintln!("gallery_jit: retained_nodes={last_nodes} commit_phase_totals=[{phases_text}]");
}

fn bench_steps() -> Vec<(&'static str, AutomationCommand)> {
    vec![
        (
            "go:table",
            AutomationCommand::Action {
                id: "gallery.go".to_owned(),
                payload: Some(UiValue::String("table".to_owned())),
            },
        ),
        (
            "go:scene.operations",
            AutomationCommand::Action {
                id: "gallery.go".to_owned(),
                payload: Some(UiValue::String("scene.operations".to_owned())),
            },
        ),
        (
            "go:agent_lanes",
            AutomationCommand::Action {
                id: "gallery.go".to_owned(),
                payload: Some(UiValue::String("agent_lanes".to_owned())),
            },
        ),
        (
            "go:button",
            AutomationCommand::Action {
                id: "gallery.go".to_owned(),
                payload: Some(UiValue::String("button".to_owned())),
            },
        ),
        (
            "toggle:density",
            AutomationCommand::Action {
                id: "gallery.toggle_density".to_owned(),
                payload: None,
            },
        ),
        (
            "toggle:mode",
            AutomationCommand::Action {
                id: "gallery.toggle_mode".to_owned(),
                payload: None,
            },
        ),
        (
            "open:palette",
            AutomationCommand::Action {
                id: "gallery.palette".to_owned(),
                payload: None,
            },
        ),
        (
            "close:palette->button",
            AutomationCommand::Action {
                id: "gallery.go".to_owned(),
                payload: Some(UiValue::String("button".to_owned())),
            },
        ),
    ]
}

#[allow(clippy::too_many_lines)]
fn run_bench(
    options: &Options,
    iterations: usize,
    #[cfg(target_arch = "aarch64")] tier: Option<AdaptiveFunctionTier>,
) -> Result<(), String> {
    let mut launch = options.launch.clone();
    launch.motion = MotionPreference::None;
    let started = Instant::now();
    let prepared = configure_view(
        gallery_view(&launch)?,
        options,
        #[cfg(target_arch = "aarch64")]
        tier.as_ref(),
    )
    .prepare()
    .map_err(|error| error.to_string())?;
    let prepare_ms = millis(started.elapsed());
    eprintln!("gallery_jit: bench iterations={iterations} prepare={prepare_ms:.1}ms");

    let reported = Rc::new(RefCell::new(None::<String>));
    let error = Rc::clone(&reported);
    gpui_rhai::gpui_platform::application().run(move |cx: &mut App| {
        install(cx);
        let host = match ScriptViewHost::new("gallery", cx) {
            Ok(host) => host,
            Err(host_error) => {
                *error.borrow_mut() = Some(host_error.to_string());
                cx.quit();
                return;
            }
        };
        let bounds = Bounds::centered(None, size(px(1280.0), px(860.0)), cx);
        let window_options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            focus: false,
            show: true,
            ..WindowOptions::default()
        };
        let mount_started = Instant::now();
        let mount_error_slot = Rc::clone(&error);
        let opened = cx.open_window(window_options, move |window, cx| {
            let mounted = prepared.mount(
                ScriptViewConfig::new("gallery").paint_background(true),
                host.clone(),
                window,
                cx,
            );
            match mounted {
                Ok(view) => cx.new(|_| BenchRoot {
                    host,
                    view: Some(view),
                }),
                Err(mount_error) => {
                    *mount_error_slot.borrow_mut() = Some(mount_error.to_string());
                    cx.new(|_| BenchRoot { host, view: None })
                }
            }
        });
        let handle = match opened {
            Ok(handle) => handle,
            Err(open_error) => {
                *error.borrow_mut() = Some(open_error.to_string());
                cx.quit();
                return;
            }
        };
        let mount_ms = millis(mount_started.elapsed());
        eprintln!("gallery_jit: mount={mount_ms:.1}ms");
        let root_entity = handle.entity(cx).expect("bench root entity");

        #[cfg(target_arch = "aarch64")]
        let bench_tier = tier.clone();
        cx.spawn(async move |cx| {
            let wait = |ms: u64, cx: &gpui_rhai::gpui::AsyncApp| {
                cx.background_executor().timer(Duration::from_millis(ms))
            };
            // Let initial frame and mount settle, then drain cold startup counters.
            wait(120, cx).await;
            let view = cx.update(|app| root_entity.read(app).view.clone());
            let Some(view) = view else {
                cx.update(|app| app.quit());
                return;
            };
            cx.update(|app| {
                let _ = view.take_performance_snapshot(app);
                let _ = view.take_render_statistics(app);
            });

            let steps = bench_steps();
            let mut results: Vec<(&'static str, Vec<BenchSample>)> = steps
                .iter()
                .map(|(name, _)| (*name, Vec::with_capacity(iterations)))
                .collect();

            for _ in 0..iterations {
                for (slot, (name, command)) in steps.iter().enumerate() {
                    let action_result = cx.update_window(handle.into(), |_, window, app| {
                        view.automate(command.clone(), window, app)
                    });
                    if let Err(err) = action_result {
                        eprintln!("gallery_jit: bench step `{name}` window error: {err}");
                        break;
                    }
                    if let Ok(Err(err)) = action_result {
                        eprintln!("gallery_jit: bench step `{name}` automate error: {err}");
                        break;
                    }
                    wait(40, cx).await;
                    let sample = cx.update(|app| {
                        let perf = view.take_performance_snapshot(app).ok();
                        let stats = view.take_render_statistics(app).ok();
                        let mut sample = BenchSample::default();
                        if let Some(snapshot) = perf {
                            sample.rhai_ms = snapshot
                                .timings
                                .iter()
                                .map(|timing| millis(timing.duration))
                                .sum();
                            sample.rhai_ops = snapshot
                                .timings
                                .iter()
                                .map(|timing| timing.operations)
                                .sum();
                            sample.rhai_renders = snapshot
                                .timings
                                .iter()
                                .filter(|timing| timing.operation == ExecutionOperation::Render)
                                .count();
                            sample.retained_nodes = snapshot.retained_nodes;
                        }
                        if let Some(render) = stats {
                            sample.host_render_ms = millis(render.host_render_time);
                            sample.build_ms = millis(render.build_time);
                            sample.poll_ms = millis(render.poll_time);
                            sample.retained_nodes = render.retained_nodes;
                            sample.island_hits = render.island_hits;
                            sample.island_misses = render.island_misses;
                            sample.island_uncached = render.island_uncached;
                            for (phase, duration) in render.commit_phases {
                                *sample.commit_phases.entry(phase).or_insert(0.0) +=
                                    millis(duration);
                            }
                        }
                        sample
                    });
                    results[slot].1.push(sample);
                }
            }

            print_bench_table(&results);
            #[cfg(target_arch = "aarch64")]
            if let Some(tier) = bench_tier.as_ref() {
                print_jit_report(tier);
            }
            cx.update(|app| app.quit());
        })
        .detach();
    });
    match reported.borrow_mut().take() {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

fn run(options: &Options) -> Result<(), String> {
    #[cfg(target_arch = "aarch64")]
    let tier = (options.mode == ExecutionMode::GrainJit).then(|| {
        AdaptiveFunctionTier::new(AdaptiveTierConfig {
            min_calls: options.min_calls,
            ..AdaptiveTierConfig::default()
        })
    });

    #[cfg(not(target_arch = "aarch64"))]
    if options.mode == ExecutionMode::GrainJit {
        eprintln!(
            "gallery_jit: native AArch64 tier unavailable on this target; falling back to Grain VM"
        );
    }

    let grain_modules = options.mode != ExecutionMode::Ast && options.grain_modules;
    eprintln!(
        "gallery_jit: mode={} grain_modules={} min_calls={} trace={} page={} theme={} density={}",
        options.mode.label(),
        grain_modules,
        options.min_calls,
        options.trace,
        options.launch.page,
        options.launch.theme,
        options.launch.density,
    );

    if let Some(iterations) = options.bench_iterations {
        return run_bench(
            options,
            iterations,
            #[cfg(target_arch = "aarch64")]
            tier,
        );
    }

    let observer: Option<CommitObserver> = if options.trace {
        #[cfg(target_arch = "aarch64")]
        let trace_tier = tier.clone();
        Some(Box::new(move |view, cx| {
            log_commit_telemetry(
                view,
                cx,
                #[cfg(target_arch = "aarch64")]
                trace_tier.as_ref(),
            );
        }))
    } else {
        None
    };

    let started = Instant::now();
    let result = run_with_observer(
        &options.launch,
        |view| {
            configure_view(
                view,
                options,
                #[cfg(target_arch = "aarch64")]
                tier.as_ref(),
            )
        },
        observer,
    );

    let elapsed = started.elapsed();
    eprintln!(
        "gallery_jit: exited after {:.2}s (status={})",
        elapsed.as_secs_f64(),
        if result.is_ok() { "ok" } else { "err" }
    );

    #[cfg(target_arch = "aarch64")]
    if let Some(tier) = tier {
        print_jit_report(&tier);
    }

    result
}

fn main() -> ExitCode {
    let options = match parse_args() {
        Ok(options) => options,
        Err(error) => {
            eprintln!("gallery_jit: {error}");
            return ExitCode::FAILURE;
        }
    };
    if options.help {
        println!("{}", usage());
        return ExitCode::SUCCESS;
    }
    match run(&options) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("gallery_jit: {error}");
            ExitCode::FAILURE
        }
    }
}
