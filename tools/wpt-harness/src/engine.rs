use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use browser::{
    Browser, BrowserOptions, EmbeddedCarrier, Profile, ProfilePersistence, TabError, TabEvent,
    TabHandle, TransportFactory,
};
use renderer::RemoteValue;
use serde_json::Value;
use url::Url;

use crate::services::{self, FrameTransport, Origin};
use crate::sidecar::Sidecar;
pub use wpt_report::Subtest;
use wpt_report::SubtestStatus;

use crate::suite::{Fuzzy, Kind, Relation, TestCase};

#[derive(Clone, Copy, Debug)]
pub struct Budgets {
    pub normal: Duration,
    pub long: Duration,
}

impl Budgets {
    pub(crate) fn for_case(self, case: &TestCase) -> Duration {
        if case.long_timeout {
            self.long
        } else {
            self.normal
        }
    }
}

const POLL: &str =
    "String(globalThis.__tinybrowser_result === undefined ? '' : globalThis.__tinybrowser_result)";

// https://html.spec.whatwg.org/multipage/imagebitmap-and-animations.html#run-the-animation-frame-callbacks
const SCREENSHOT_FRAMES: u32 = 3;

const IDLE_POLL: Duration = Duration::from_micros(200);

const MAX_SLEEP: Duration = Duration::from_millis(50);

pub use wpt_report::Status;

#[derive(Clone, Debug)]
pub struct Outcome {
    pub id: String,
    pub kind: Kind,
    pub status: Status,
    pub message: Option<String>,
    pub subtests: Vec<Subtest>,
    pub duration: Duration,
}

pub struct Session {
    root: PathBuf,
    content_types: HashMap<String, String>,
    budgets: Budgets,
    sidecar: Option<Sidecar>,
    virtual_time: bool,
    engine: Option<Engine>,
}

struct Engine {
    runtime: tokio::runtime::Runtime,
    local: tokio::task::LocalSet,
    browser: Browser,
    manual: Option<Arc<net::ManualClock>>,
}

impl Session {
    #[must_use]
    pub fn new(
        root: &Path,
        content_types: HashMap<String, String>,
        budgets: Budgets,
        sidecar: Option<Sidecar>,
        virtual_time: bool,
    ) -> Self {
        Self {
            root: root.to_path_buf(),
            content_types,
            budgets,
            sidecar,
            virtual_time,
            engine: None,
        }
    }

    pub fn run(&mut self, case: &TestCase) -> Outcome {
        let started = Instant::now();
        let budgets = self.budgets;
        let outcome = match self.engine() {
            Ok(engine) => engine.run(case, budgets),
            Err(failure) => Err(failure),
        };
        let (status, message, subtests) = match outcome {
            Ok(result) => (result.status, result.message, result.subtests),
            Err(failure) => {
                let (status, message) = failure.into_parts();
                let subtests = vec![Subtest {
                    name: "Test".into(),
                    status: match status {
                        Status::Pass => SubtestStatus::Pass,
                        Status::Fail => SubtestStatus::Fail,
                        Status::Timeout => SubtestStatus::Timeout,
                        Status::Error => SubtestStatus::NotRun,
                        Status::Skip => SubtestStatus::Skip,
                    },
                    message: message.clone(),
                }];
                (status, message, subtests)
            }
        };
        Outcome {
            id: case.id(),
            kind: case.kind,
            status,
            message,
            subtests,
            duration: started.elapsed(),
        }
    }

    fn engine(&mut self) -> Result<&mut Engine, Failure> {
        if self.engine.is_none() {
            self.engine = Some(self.launch()?);
        }
        Ok(self.engine.as_mut().expect("the engine was just built"))
    }

    fn launch(&self) -> Result<Engine, Failure> {
        // https://w3c.github.io/hr-time/#dfn-monotonic-clock
        let manual = self.virtual_time.then(|| Arc::new(net::ManualClock::new()));
        let clock = manual.as_ref().map_or_else(net::Clock::default, |manual| {
            net::Clock::new(Arc::clone(manual))
        });
        let origin = Arc::new(Origin::new(self.root.clone(), self.content_types.clone()));
        let transport: Arc<dyn net::Transport> =
            Arc::new(FrameTransport::new(origin, self.sidecar));
        let factory: TransportFactory = Arc::new(move |_options| Arc::clone(&transport));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| Failure::Error(format!("harness runtime: {error}")))?;
        let local = tokio::task::LocalSet::new();
        let turn_budget = self.budgets.long.max(self.budgets.normal);
        let browser = {
            let _entered = local.enter();
            runtime.block_on(local.run_until(async {
                Browser::new(BrowserOptions {
                    profile: Profile::default(),
                    persistence: ProfilePersistence::Memory,
                    network: net::AgentOptions {
                        clock,
                        ..net::AgentOptions::default()
                    },
                    transport: factory,
                    carrier: Arc::new(EmbeddedCarrier::new().with_turn_budget(turn_budget)),
                })
                .map_err(|error| Failure::Error(format!("browser: {error}")))
            }))?
        };
        Ok(Engine {
            runtime,
            local,
            browser,
            manual,
        })
    }

    pub fn close(self) {
        let Some(engine) = self.engine else {
            return;
        };
        let Engine {
            runtime,
            local,
            browser,
            manual: _,
        } = engine;
        let _entered = local.enter();
        let _ = runtime.block_on(local.run_until(browser.close()));
    }
}

impl Engine {
    fn run(&mut self, case: &TestCase, budgets: Budgets) -> Result<Completed, Failure> {
        let deadline = Instant::now() + budgets.for_case(case);
        let target = target_url(&case.relative);
        let Engine {
            runtime,
            local,
            browser,
            manual,
        } = self;
        let _entered = local.enter();
        runtime.block_on(local.run_until(async move {
            let handle = browser.handle().clone();
            let context = handle
                .create_user_context()
                .await
                .map_err(|error| Failure::Error(format!("browser context: {error}")))?;
            let tab = handle
                .create_tab_in(context.clone())
                .await
                .map_err(|error| Failure::Error(format!("browser tab: {error}")))?;
            let run = Run {
                target,
                clock: manual.clone(),
                deadline,
            };
            let mut result = match case.kind {
                Kind::Testharness => run_testharness(&tab, &run).await,
                Kind::Crashtest => run_crashtest(&tab, &run).await,
                Kind::Reftest => run_reftest(&tab, &run, case).await,
                Kind::Testdriver => Err(Failure::Skip(
                    "testdriver requires the WebDriver lane".into(),
                )),
            };
            let tab_id = tab.id();
            drop(tab);
            if let Err(error) = handle.close_tab(tab_id).await {
                result = result.and(Err(Failure::Error(format!("close tab: {error}"))));
            }
            if let Err(error) = handle.remove_user_context(&context).await {
                result = result.and(Err(Failure::Error(format!("remove user context: {error}"))));
            }
            result
        }))
    }
}

struct Run {
    target: Url,
    clock: Option<Arc<net::ManualClock>>,
    deadline: Instant,
}

impl Run {
    fn room(&self) -> Result<(), Failure> {
        if Instant::now() >= self.deadline {
            Err(Failure::Timeout)
        } else {
            Ok(())
        }
    }

    async fn within<T>(
        &self,
        call: impl Future<Output = Result<T, TabError>>,
    ) -> Result<T, Failure> {
        let deadline = tokio::time::Instant::from_std(self.deadline);
        match tokio::time::timeout_at(deadline, call).await {
            Ok(result) => result.map_err(Failure::Tab),
            Err(_) => Err(Failure::Timeout),
        }
    }

    fn with_target(&self, target: Url) -> Self {
        Self {
            target,
            clock: self.clock.clone(),
            deadline: self.deadline,
        }
    }
}

fn target_url(relative: &str) -> Url {
    Url::parse(&format!("{}{relative}", services::base_for(relative))).expect("a WPT test URL")
}

struct Completed {
    status: Status,
    message: Option<String>,
    subtests: Vec<Subtest>,
}

enum Failure {
    Tab(TabError),
    Timeout,
    Error(String),
    Skip(String),
}

impl Failure {
    fn into_parts(self) -> (Status, Option<String>) {
        match self {
            Self::Tab(error) => (Status::Error, Some(error.to_string())),
            Self::Timeout => (Status::Timeout, Some("harness budget elapsed".into())),
            Self::Error(message) => (Status::Error, Some(message)),
            Self::Skip(message) => (Status::Skip, Some(message)),
        }
    }
}

async fn advance(run: &Run, schedule: renderer::ScheduleState) -> Result<(), Failure> {
    let Some(nanos) = schedule.next_task_nanos else {
        tokio::time::sleep(IDLE_POLL).await;
        return Ok(());
    };
    let delay = Duration::from_nanos(nanos);
    if delay.is_zero() {
        tokio::task::yield_now().await;
        return Ok(());
    }
    // https://w3c.github.io/hr-time/#dfn-monotonic-clock — the clock is shared with host work the page started (tab and frame loads), so a jump is bounded; the caller re-reads the schedule after each step and only then skips further.
    let delay = delay.min(MAX_SLEEP);
    match &run.clock {
        Some(clock) => clock.advance(delay),
        None => tokio::time::sleep(delay).await,
    }
    Ok(())
}

async fn idle(tab: &TabHandle, run: &Run) -> Result<(), Failure> {
    let schedule = run.within(tab.schedule_state()).await?;
    if schedule.pending_dials || schedule.active_workers {
        run.room()?;
        tokio::time::sleep(IDLE_POLL).await;
        return Ok(());
    }
    advance(run, schedule).await
}

async fn open(tab: &TabHandle, run: &Run) -> Result<(), Failure> {
    let mut events = tab.subscribe().map_err(Failure::Tab)?;
    run.within(tab.goto(run.target.as_str())).await?;
    loop {
        while let Ok(event) = events.try_recv() {
            match event {
                TabEvent::Load => return Ok(()),
                TabEvent::NavigationFailed(failure) => {
                    return Err(Failure::Error(format!("navigation failed: {failure:?}")));
                }
                _ => {}
            }
        }
        run.room()?;
        idle(tab, run).await?;
    }
}

async fn run_testharness(tab: &TabHandle, run: &Run) -> Result<Completed, Failure> {
    open(tab, run).await?;
    loop {
        let result = run.within(tab.evaluate(POLL)).await?;
        if !result.is_empty() {
            return parse_result(&result);
        }
        run.room()?;
        idle(tab, run).await?;
    }
}

async fn run_crashtest(tab: &TabHandle, run: &Run) -> Result<Completed, Failure> {
    open(tab, run).await?;
    loop {
        let schedule = run.within(tab.schedule_state()).await?;
        if schedule.pending_dials || schedule.active_workers {
            run.room()?;
            tokio::time::sleep(IDLE_POLL).await;
            continue;
        }
        if schedule.next_task_nanos.is_none() {
            return Ok(Completed {
                status: Status::Pass,
                message: None,
                subtests: vec![Subtest {
                    name: "Crashtest".into(),
                    status: SubtestStatus::Pass,
                    message: None,
                }],
            });
        }
        run.room()?;
        advance(run, schedule).await?;
    }
}

async fn run_reftest(tab: &TabHandle, run: &Run, case: &TestCase) -> Result<Completed, Failure> {
    run.within(tab.set_viewport(renderer::DEFAULT_VIEWPORT))
        .await?;
    open(tab, run).await?;
    settle(tab, run, true).await?;
    let test = render_image(tab, run).await?;
    let mut differing = Vec::new();
    for reference in &case.refs {
        let reference_run = run.with_target(target_url(&reference.relative));
        open(tab, &reference_run).await?;
        settle(tab, &reference_run, false).await?;
        let image = render_image(tab, &reference_run).await?;
        let diff = compare_reftest(&test, &image, case.fuzzy.as_ref(), reference.relation);
        if !diff.matches {
            differing.push(format!(
                "{} (max channel difference {}, {} pixels)",
                reference.relative, diff.max_difference, diff.differing
            ));
        }
    }
    let subtest = |status: SubtestStatus, message: Option<String>| Subtest {
        name: "Reftest".into(),
        status,
        message,
    };
    if differing.is_empty() {
        Ok(Completed {
            status: Status::Pass,
            message: None,
            subtests: vec![subtest(SubtestStatus::Pass, None)],
        })
    } else {
        let message = format!("differs from {}", differing.join(", "));
        Ok(Completed {
            status: Status::Fail,
            message: Some(message.clone()),
            subtests: vec![subtest(SubtestStatus::Fail, Some(message))],
        })
    }
}

async fn render_image(tab: &TabHandle, run: &Run) -> Result<renderer::RgbaImage, Failure> {
    let frame = run.within(tab.render()).await?;
    Ok(renderer::RgbaImage {
        width: frame.width,
        height: frame.height,
        data: frame.pixels,
    })
}

async fn has_pending_frame_callbacks(tab: &TabHandle, run: &Run) -> bool {
    matches!(
        run.within(tab.execute_browser_script("String(host.__tbPendingFrameCallbacks())"))
            .await,
        Ok(RemoteValue::String(count)) if count != "0"
    )
}

// https://web-platform-tests.org/writing-tests/reftests.html#reftest-wait
async fn settle(tab: &TabHandle, run: &Run, fire_test_rendered: bool) -> Result<(), Failure> {
    let mut rendered = false;
    // https://html.spec.whatwg.org/multipage/imagebitmap-and-animations.html#run-the-animation-frame-callbacks
    let mut frames_left = SCREENSHOT_FRAMES;
    loop {
        let schedule = run.within(tab.schedule_state()).await?;
        if schedule.pending_dials || schedule.active_workers {
            run.room()?;
            tokio::time::sleep(IDLE_POLL).await;
            continue;
        }
        if fire_test_rendered && !rendered {
            let _ = run
                .within(tab.evaluate("document.dispatchEvent(new Event('TestRendered'))"))
                .await;
            rendered = true;
            continue;
        }
        let waiting = run
            .within(
                tab.evaluate("String(document.documentElement.classList.contains('reftest-wait'))"),
            )
            .await?;
        if waiting != "true" {
            if frames_left > 0 && has_pending_frame_callbacks(tab, run).await {
                frames_left -= 1;
                if schedule.next_task_nanos.is_some() {
                    advance(run, schedule).await?;
                    continue;
                }
            }
            return Ok(());
        }
        run.room()?;
        if schedule.next_task_nanos.is_none() {
            return Err(Failure::Timeout);
        }
        advance(run, schedule).await?;
    }
}

fn compare_reftest(
    test: &renderer::RgbaImage,
    reference: &renderer::RgbaImage,
    fuzzy: Option<&Fuzzy>,
    relation: Relation,
) -> Diff {
    let (max_difference, differing) =
        if test.width != reference.width || test.height != reference.height {
            (u8::MAX, u64::from(test.width) * u64::from(test.height))
        } else {
            let mut max_difference = 0u8;
            let mut differing = 0u64;
            for (left, right) in test
                .data
                .as_chunks::<4>()
                .0
                .iter()
                .zip(reference.data.as_chunks::<4>().0.iter())
            {
                let mut pixel = 0u8;
                for channel in 0..4 {
                    pixel = pixel.max(left[channel].abs_diff(right[channel]));
                }
                if pixel > 0 {
                    differing += 1;
                    max_difference = max_difference.max(pixel);
                }
            }
            (max_difference, differing)
        };
    let matches = match fuzzy {
        Some(fuzzy) => max_difference <= fuzzy.max_difference && differing <= fuzzy.total_pixels,
        None => differing == 0,
    };
    Diff {
        max_difference,
        differing,
        matches: match relation {
            Relation::Match => matches,
            Relation::Mismatch => !matches,
        },
    }
}

struct Diff {
    max_difference: u8,
    differing: u64,
    matches: bool,
}

fn parse_result(raw: &str) -> Result<Completed, Failure> {
    let value: Value = serde_json::from_str(raw)
        .map_err(|error| Failure::Error(format!("bad harness result: {error}")))?;
    let harness_status = value
        .get("status")
        .and_then(Value::as_u64)
        .ok_or_else(|| Failure::Error("harness result has no status".into()))?;
    let subtests: Vec<Subtest> = value
        .get("tests")
        .and_then(Value::as_array)
        .map(|tests| tests.iter().map(parse_subtest).collect::<Result<_, _>>())
        .transpose()?
        .unwrap_or_default();
    let status = match harness_status {
        0 if subtests
            .iter()
            .all(|subtest| subtest.status == SubtestStatus::Pass) =>
        {
            Status::Pass
        }
        0 => Status::Fail,
        1 => Status::Error,
        2 => Status::Timeout,
        3 => Status::Skip,
        other => {
            return Err(Failure::Error(format!(
                "harness reported unknown status code {other}"
            )));
        }
    };
    let message = value
        .get("message")
        .and_then(Value::as_str)
        .filter(|message| !message.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            subtests
                .iter()
                .find(|subtest| subtest.status != SubtestStatus::Pass)
                .and_then(|subtest| subtest.message.clone())
        });
    Ok(Completed {
        status,
        message,
        subtests,
    })
}

fn parse_subtest(value: &Value) -> Result<Subtest, Failure> {
    let code = value.get("status").and_then(Value::as_u64).unwrap_or(3);
    let status = SubtestStatus::from_harness_code(code)
        .ok_or_else(|| Failure::Error(format!("subtest reported unknown status code {code}")))?;
    Ok(Subtest {
        name: value
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("Test")
            .to_owned(),
        status,
        message: value
            .get("message")
            .and_then(Value::as_str)
            .filter(|message| !message.is_empty())
            .map(str::to_owned),
    })
}

#[cfg(test)]
mod reftest_tests {
    use super::{Fuzzy, Relation, compare_reftest};
    use renderer::RgbaImage;

    fn solid(pixel: [u8; 4]) -> RgbaImage {
        RgbaImage {
            width: 2,
            height: 2,
            data: pixel.iter().copied().cycle().take(16).collect(),
        }
    }

    #[test]
    fn exact_match_and_mismatch() {
        let same = compare_reftest(
            &solid([1, 2, 3, 4]),
            &solid([1, 2, 3, 4]),
            None,
            Relation::Match,
        );
        assert!(same.matches);
        assert_eq!((same.max_difference, same.differing), (0, 0));
        let inverted = compare_reftest(
            &solid([1, 2, 3, 4]),
            &solid([1, 2, 3, 4]),
            None,
            Relation::Mismatch,
        );
        assert!(!inverted.matches);
    }

    #[test]
    fn fuzzy_tolerance_is_two_bounds() {
        let fuzzy = Some(Fuzzy {
            max_difference: 1,
            total_pixels: 4,
        });
        let pass = compare_reftest(
            &solid([0, 0, 0, 0]),
            &solid([1, 0, 0, 0]),
            fuzzy.as_ref(),
            Relation::Match,
        );
        assert!(pass.matches);
        assert_eq!((pass.max_difference, pass.differing), (1, 4));
        let too_many = compare_reftest(
            &solid([0, 0, 0, 0]),
            &solid([1, 0, 0, 0]),
            Some(&Fuzzy {
                max_difference: 1,
                total_pixels: 3,
            }),
            Relation::Match,
        );
        assert!(!too_many.matches);
        let too_different = compare_reftest(
            &solid([0, 0, 0, 0]),
            &solid([2, 0, 0, 0]),
            fuzzy.as_ref(),
            Relation::Match,
        );
        assert!(!too_different.matches);
    }

    #[test]
    fn a_size_change_never_matches() {
        let small = RgbaImage {
            width: 1,
            height: 1,
            data: vec![0, 0, 0, 0],
        };
        let large = RgbaImage {
            width: 2,
            height: 1,
            data: vec![0; 8],
        };
        assert!(!compare_reftest(&small, &large, None, Relation::Match).matches);
        assert!(compare_reftest(&small, &large, None, Relation::Mismatch).matches);
    }
}
