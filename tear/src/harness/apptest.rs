//! [`AppTest`]: a test of one app with its model beside it, plus the harness's per-step ping
//! (M-ALL-1) and Finish step (M-ALL-3). See the module docs of [`crate::harness`].

use super::daemon::Daemon;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;
use tear_host::{ErasedTest, Failure, GenDesc, Host, HostCtx, Hosts, Sent, Test, TestInfo, World};

/// What a test's hooks see of a trial: the model, the step, the seed, the planted bug and the
/// trial's tear context (data dir).
pub struct Ctx<S> {
    pub state: S,
    /// 0 at open, then the step being performed.
    pub step: usize,
    pub seed: u64,
    pub bug: Option<String>,
    pub host: HostCtx,
}

impl<S> Ctx<S> {
    /// True when the planted bug `name` is selected (`--plant-bug` / `--bug-name`).
    pub fn bug(&self, name: &str) -> bool {
        self.bug.as_deref() == Some(name)
    }
}

/// One weighted choice: an exact action or a named generator drawn from tear's tape (so the
/// value replays and shrinks). Same API as `tear_host::Choice`.
pub struct Choice<A> {
    weight: u32,
    kind: Kind<A>,
}

enum Kind<A> {
    Exact(A),
    Generated(String, GenDesc),
}

impl<A> Choice<A> {
    pub fn exact(action: A) -> Self {
        Self {
            weight: 1,
            kind: Kind::Exact(action),
        }
    }

    /// A generator whose drawn JSON decodes as the test's Action.
    pub fn generated(name: impl Into<String>, gen_desc: GenDesc) -> Self {
        Self {
            weight: 1,
            kind: Kind::Generated(name.into(), gen_desc),
        }
    }

    #[must_use]
    pub fn weight(mut self, weight: u32) -> Self {
        self.weight = weight.max(1);
        self
    }

    fn into_tear(self) -> tear_host::Choice<Step<A>> {
        let c = match self.kind {
            Kind::Exact(a) => tear_host::Choice::exact(Step::Act(a)),
            Kind::Generated(name, g) => tear_host::Choice::generated(name, g),
        };
        c.weight(self.weight)
    }
}

/// The harness's action: the Finish step (the JSON string "Finish") or one of the test's.
#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Step<A> {
    Finish(FinishTag),
    Act(A),
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum FinishTag {
    Finish,
}

/// A test of one app that keeps its model beside the app. tear-host splits a test into hosts that
/// own apps and a test that sends to them; [`test`] serves an AppTest as one host "app" holding
/// the app and the model, and a test that sends it each action and runs check against it. The
/// model (State) is the world's state from each reply on, so a failure's steps show it.
pub trait AppTest: Send + Sync + 'static {
    type App: Send + 'static;
    type Action: Serialize + DeserializeOwned + Send;
    type Reply: Serialize;
    type State: Serialize + Send + Default + 'static;

    /// `max_steps` also places the forced Finish step: the trial's step `max_steps` is Finish.
    fn info(&self) -> TestInfo;
    fn open(&self, ctx: &mut Ctx<Self::State>) -> Result<Self::App, Failure>;
    /// Keep the order stable (always-available choices first); the harness puts Finish before them.
    fn choices(&self, app: &Self::App, ctx: &Ctx<Self::State>) -> Vec<Choice<Self::Action>>;
    fn act(
        &self,
        app: &mut Self::App,
        action: Self::Action,
        ctx: &mut Ctx<Self::State>,
    ) -> Result<Self::Reply, Failure>;

    /// A concurrent step's actions, one reply each in order; by default one at a time.
    fn round(
        &self,
        app: &mut Self::App,
        actions: Vec<Self::Action>,
        ctx: &mut Ctx<Self::State>,
    ) -> Result<Vec<Self::Reply>, Failure> {
        actions.into_iter().map(|a| self.act(app, a, ctx)).collect()
    }

    /// At quiet after open and every step (not after Finish). Assertions only.
    fn check(&self, _app: &Self::App, _ctx: &Ctx<Self::State>) -> Result<(), Failure> {
        Ok(())
    }

    fn observe(&self, _app: &Self::App) -> Value {
        Value::Null
    }

    /// The daemons that must answer session.ping after every step (M-ALL-1) and that Finish stops
    /// and leak-checks (M-ALL-3). Leave out a daemon the test killed on purpose until it's back.
    fn daemons<'a>(&self, _app: &'a mut Self::App) -> Vec<&'a mut Daemon> {
        Vec::new()
    }

    /// Runs in the Finish step before the daemons stop (final checks that need them alive).
    fn finish(&self, _app: &mut Self::App, _ctx: &mut Ctx<Self::State>) -> Result<(), Failure> {
        Ok(())
    }

    /// End of trial (also after a failure). Dropping a Daemon kills it by PID and removes its
    /// files without judging; the judging happened in Finish.
    fn close(&self, app: Self::App) {
        drop(app);
    }
}

const HOST: &str = "app";

pub fn test<T: AppTest>(t: T) -> Box<dyn ErasedTest> {
    let max_steps = t.info().max_steps.unwrap_or(32) as usize;
    Box::new(Single(Arc::new(t), max_steps))
}

struct Single<T>(Arc<T>, usize);
struct SingleHost<T>(Arc<T>);

pub struct Trial<T: AppTest> {
    app: T::App,
    ctx: Ctx<T::State>,
    finished: bool,
}

fn ping_all<T: AppTest>(t: &T, app: &mut T::App) -> Result<(), Failure> {
    for d in t.daemons(app) {
        d.ping()?;
    }
    Ok(())
}

fn finish<T: AppTest>(t: &T, trial: &mut Trial<T>) -> Result<Value, Failure> {
    trial.finished = true;
    t.finish(&mut trial.app, &mut trial.ctx)?;
    for d in t.daemons(&mut trial.app) {
        d.finish()?;
    }
    Ok(json!("finished"))
}

fn to_value<R: Serialize>(r: R) -> Result<Value, Failure> {
    let mut v =
        serde_json::to_value(r).map_err(|e| Failure::assert("reply-json", e.to_string()))?;
    no_negative_zero(&mut v);
    Ok(v)
}

/// tear refuses -0.0 in frames (JSON can't carry the sign), and Blender and matrix maths produce
/// it freely; replies and states go out with 0.0 instead.
pub fn no_negative_zero(v: &mut Value) {
    match v {
        Value::Number(n)
            if n.as_f64() == Some(0.0) && n.as_f64().is_some_and(|x| x.is_sign_negative()) =>
        {
            *v = json!(0.0)
        }
        Value::Array(a) => a.iter_mut().for_each(no_negative_zero),
        Value::Object(o) => o.values_mut().for_each(no_negative_zero),
        _ => {}
    }
}

impl<T: AppTest> Host for SingleHost<T> {
    type App = Trial<T>;
    type Action = Step<T::Action>;
    type Reply = Value;
    type Snap = Value;

    fn open(&self, ctx: &HostCtx) -> Result<Trial<T>, Failure> {
        let mut ctx = Ctx {
            state: T::State::default(),
            step: 0,
            seed: ctx.seed,
            bug: ctx.bug.clone(),
            host: ctx.clone(),
        };
        let mut app = self.0.open(&mut ctx)?;
        ping_all(&*self.0, &mut app)?;
        Ok(Trial {
            app,
            ctx,
            finished: false,
        })
    }

    fn act(
        &self,
        t: &mut Trial<T>,
        action: Step<T::Action>,
        _ctx: &HostCtx,
    ) -> Result<Value, Failure> {
        t.ctx.step += 1;
        let t0 = std::time::Instant::now();
        let label = match &action {
            Step::Finish(_) => "Finish".to_string(),
            Step::Act(a) => serde_json::to_string(a)
                .unwrap_or_default()
                .chars()
                .take(60)
                .collect(),
        };
        let out = match action {
            Step::Finish(_) => finish(&*self.0, t),
            Step::Act(a) => {
                let r = self.0.act(&mut t.app, a, &mut t.ctx)?;
                ping_all(&*self.0, &mut t.app)?;
                to_value(r)
            }
        };
        eprintln!("BA_ACT_MS {} {}", t0.elapsed().as_millis(), label);
        out
    }

    fn round(
        &self,
        t: &mut Trial<T>,
        actions: Vec<Step<T::Action>>,
        _ctx: &HostCtx,
    ) -> Result<Vec<Value>, Failure> {
        t.ctx.step += 1;
        let t0 = std::time::Instant::now();
        let _timer = RoundTimer(
            t0,
            actions
                .iter()
                .map(|a| match a {
                    Step::Finish(_) => "Finish".to_string(),
                    Step::Act(a) => serde_json::to_string(a)
                        .unwrap_or_default()
                        .chars()
                        .take(70)
                        .collect(),
                })
                .collect::<Vec<_>>()
                .join(" | "),
        );
        let mut acts = Vec::new();
        let mut fin = false;
        for a in actions {
            match a {
                Step::Finish(_) => fin = true,
                Step::Act(a) => acts.push(a),
            }
        }
        let n = acts.len();
        let mut out: Vec<Value> = self
            .0
            .round(&mut t.app, acts, &mut t.ctx)?
            .into_iter()
            .map(to_value)
            .collect::<Result<_, _>>()?;
        if n > 0 {
            ping_all(&*self.0, &mut t.app)?;
        }
        if fin {
            out.push(finish(&*self.0, t)?);
        }
        Ok(out)
    }

    fn observe(&self, t: &Trial<T>, _ctx: &HostCtx) -> Option<Value> {
        Some(self.0.observe(&t.app))
    }

    fn close(&self, t: Trial<T>, _ctx: &HostCtx) {
        self.0.close(t.app);
    }
}

impl<T: AppTest> Test for Single<T> {
    type State = Value;
    type Action = Step<T::Action>;

    fn info(&self) -> TestInfo {
        let mut info = self.0.info();
        info.hosts = vec![HOST.to_string()];
        info
    }

    fn hosts(&self) -> Hosts {
        Hosts::new().host(HOST, SingleHost(self.0.clone()))
    }

    fn state(&self) -> Value {
        Value::Null
    }

    fn choices(&self, w: &World<'_, Value>) -> Vec<tear_host::Choice<Step<T::Action>>> {
        let t = w.app::<Trial<T>>(HOST);
        if t.finished {
            return Vec::new();
        }
        let fin = tear_host::Choice::exact(Step::Finish(FinishTag::Finish));
        if t.ctx.step + 1 >= self.1 {
            return vec![fin];
        }
        let mut out = vec![fin.weight(1)];
        out.extend(
            self.0
                .choices(&t.app, &t.ctx)
                .into_iter()
                .map(Choice::into_tear),
        );
        out
    }

    fn act(&self, w: &mut World<'_, Value>, action: Step<T::Action>) -> Result<(), Failure> {
        w.send(HOST, action);
        Ok(())
    }

    fn reply(&self, w: &mut World<'_, Value>, _sent: &Sent, _reply: Value) -> Result<(), Failure> {
        let mut state = serde_json::to_value(&w.app::<Trial<T>>(HOST).ctx.state)
            .map_err(|e| Failure::assert("state", e.to_string()))?;
        no_negative_zero(&mut state);
        *w.state = state;
        Ok(())
    }

    fn check(&self, w: &World<'_, Value>) -> Result<(), Failure> {
        let t = w.app::<Trial<T>>(HOST);
        if t.finished {
            return Ok(());
        }
        self.0.check(&t.app, &t.ctx)
    }
}

struct RoundTimer(std::time::Instant, String);
impl Drop for RoundTimer {
    fn drop(&mut self) {
        eprintln!("BA_ACT_MS {} Round {}", self.0.elapsed().as_millis(), self.1);
    }
}
