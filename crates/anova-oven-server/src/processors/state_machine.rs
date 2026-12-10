//! State machine processor.
//!
//! Owns canonical oven/app state and orchestrates WebSocket + store
//! effects via pure reducers. Phase 4 builds out the transition logic, pending
//! command tracker, and read-model snapshot. The processor is *built* here
//! but not yet wired into `main.rs` — Phase 5 will swap HTTP handlers onto it.
//!
//! Side effects are returned as `SmEffect` values and dispatched by the outer
//! event loop, keeping [`reduce_command`] / [`reduce_event`] free of IO and
//! directly unit-testable.

#![allow(dead_code)]

use std::time::{Duration, Instant};

use anova_oven_api::{
    CookProgress, CurrentCook, HistoryEntry, OvenStatus, Recipe, ScheduledStart, Stage,
};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::protocol::stages;
use crate::read_model::ReadModel;
use crate::runtime::types::{
    CommandFailure, ControlRequest, CookExtras, CurrentCookReason, HistoryReason, OvenControl,
    OvenCook, SmError, StartedFrom, StateMachineCommand, StateMachineEvent, StoreCommand,
    StoreError, StoreEvent, TransitionOrigin, WsCommand, WsEvent,
};
use crate::schedule::{Scheduled, ScheduledCook};

// ─── Canonical state ─────────────────────────────────────────────────────────

#[derive(Clone, Debug, Default)]
pub struct SmState {
    pub connectivity: Connectivity,
    pub lifecycle: Lifecycle,
    pub last_origin: Option<TransitionOrigin>,
    pub pending: PendingTracker,
    pub status: Option<OvenStatus>,
    /// The oven's own view of the running cook, from the latest state.
    pub oven_cook: Option<OvenCook>,
    pub current_cook: Option<CurrentCook>,
    pub cook_progress: Option<CookProgress>,
    pub recipes: Vec<Recipe>,
    pub history: Vec<HistoryEntry>,
    /// Local mode: the server is the oven's cloud. Command acks come from the
    /// oven's own state, sent just before the ack, and the controls Anova's
    /// cloud refused are available.
    pub local: bool,
    /// Local mode: how far short of its setpoint a preheat may stall and
    /// still count as reached (see [`settle_preheat`]).
    pub preheat_tolerance_c: f32,
    /// The preheat being watched for a stall short of its setpoint.
    pub preheat_watch: Option<PreheatWatch>,
    /// The cook the server stopped because it was done and its recipe said
    /// to turn the oven off, so it's stopped once.
    pub turned_off: Option<String>,
    /// Local mode: a mid-cook "at the end" choice, by cook ID, with `true`
    /// = turn the oven off. It wins over a journal read that predates it,
    /// so a refresh already on its way can't undo it.
    pub at_end_choice: Option<(String, bool)>,
    /// Local mode: the cook set to start later.
    pub scheduled: Option<Scheduled>,
    /// Local mode: a descale sent, by request ID, that the oven hasn't yet
    /// reported or acked. Until then the oven still says it's idle, so this
    /// keeps a start, a scheduled cook or a second descale from following it.
    pub descale_sent: Option<(String, Instant)>,
    /// The recipes have been read at least once, so a scheduled recipe
    /// missing from them is really gone.
    pub recipes_loaded: bool,
    /// Local mode: what the stage after a preheat is to run, once a
    /// temperature has gone to the running preheat (see [`AfterPreheat`]).
    pub after_preheat: Option<AfterPreheat>,
}

/// The bulb and setpoint the stage after a preheat is to run. When a
/// preheat ends, the oven gives the next stage the setpoint the preheat was
/// last set to with `SET_TEMPERATURE_BULBS`, overriding what an
/// `UPDATE_COOK_STAGES` gave that stage (APO v1, firmware 2.1.16: a preheat
/// changed from 60 to 70 °C went on to a cook stage of 80 °C at 70 °C). So
/// the server puts the stage's own setpoint back when it starts.
#[derive(Clone, Debug, PartialEq)]
pub struct AfterPreheat {
    pub cook_id: String,
    pub stage_index: usize,
    pub mode: String,
    pub celsius: f32,
}

/// How long a sent descale counts as on its way without the oven reporting
/// or acking it: long enough for any ack, short enough that a lost one
/// doesn't block starts for long.
const DESCALE_SENT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a preheat must stay within [`SmState::preheat_tolerance_c`] of
/// its setpoint before the server treats it as reached: a couple of reports
/// at the oven's 5s cooking rate, so one noisy sample doesn't end it.
const PREHEAT_SETTLE_WINDOW: Duration = Duration::from_secs(10);

/// A preheat the server is watching, by the oven's stage ID.
#[derive(Clone, Debug)]
pub struct PreheatWatch {
    stage_id: String,
    /// When the temperature came within tolerance, while it stays there.
    near_since: Option<Instant>,
    /// Treated as reached: the next stage was started, or it waits for the
    /// user and the cook shows as waiting.
    reached: bool,
}

#[derive(Clone, Debug, Default)]
pub enum Connectivity {
    #[default]
    Disconnected,
    Connected {
        cooker_id: Option<String>,
    },
}

impl Connectivity {
    pub fn cooker_id(&self) -> Option<&str> {
        match self {
            Connectivity::Connected {
                cooker_id: Some(id),
            } => Some(id.as_str()),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Lifecycle {
    #[default]
    Idle,
    StartPending,
    Cooking,
    StopPending,
}

#[derive(Clone, Debug, Default)]
pub struct PendingTracker {
    pub start: Option<PendingStart>,
    pub stop: Option<PendingStop>,
    /// Controls sent and not yet acked, as (request id, name). Bounded: an
    /// ack, a failure or [`MAX_PENDING_CONTROLS`] newer ones clear an entry.
    pub controls: Vec<(String, &'static str)>,
}

/// Every control is acked or timed out within seconds, so this only bounds
/// a run of controls whose acks went missing. One request can send up to
/// three commands (a bulb switch in a preheat: bulbs, steam, stages), so
/// this keeps about the last ten requests.
const MAX_PENDING_CONTROLS: usize = 32;

#[derive(Clone, Debug)]
pub struct PendingStart {
    pub request_id: String,
    pub first_stage_id: Option<String>,
}

#[derive(Clone, Debug)]
pub struct PendingStop {
    pub request_id: String,
}

impl SmState {
    /// The oven is descaling, or a descale has just been sent to it.
    fn descaling(&self) -> bool {
        self.status.as_ref().is_some_and(|s| s.is_descaling())
            || self
                .descale_sent
                .as_ref()
                .is_some_and(|(_, at)| at.elapsed() < DESCALE_SENT_TIMEOUT)
    }

    pub fn new() -> Self {
        Self::default()
    }

    pub fn to_read_model(&self) -> ReadModel {
        ReadModel {
            status: self.status.clone(),
            current_cook: self.current_cook.clone(),
            recipes: self.recipes.clone(),
            history: self.history.clone(),
            last_transition_origin: self.last_origin,
            scheduled_start: self.scheduled_start(),
        }
    }

    /// The scheduled cook as clients see it, titled from the recipe as it is
    /// now.
    pub fn scheduled_start(&self) -> Option<ScheduledStart> {
        let scheduled = self.scheduled.as_ref()?;
        let (title, recipe_id) = match &scheduled.cook {
            ScheduledCook::Recipe { recipe_id } => (
                self.recipes
                    .iter()
                    .find(|r| &r.id == recipe_id)
                    .map_or_else(|| recipe_id.clone(), |r| r.title.clone()),
                Some(recipe_id.clone()),
            ),
            ScheduledCook::Manual { title, .. } => (title.clone(), None),
        };
        Some(ScheduledStart {
            at: scheduled.at.to_string(),
            title,
            recipe_id,
        })
    }

    fn set_lifecycle(&mut self, next: Lifecycle, origin: TransitionOrigin) {
        if self.lifecycle != next {
            debug!(
                target: "sm",
                from = ?self.lifecycle,
                to = ?next,
                origin = ?origin,
                "lifecycle transition"
            );
        }
        self.lifecycle = next;
        self.last_origin = Some(origin);
    }
}

// ─── Effects ─────────────────────────────────────────────────────────────────

/// Side effects a reducer asks the outer loop to perform. Replies to
/// [`StateMachineCommand`] are delivered via the caller's `oneshot` and do not
/// appear here — keeping the effect list focused on external IO and scheduling.
#[derive(Debug)]
pub enum SmEffect {
    Ws(WsCommand),
    Store(StoreCommand),
    PublishReadModel,
    /// Announce a command the oven didn't carry out.
    CommandFailed(CommandFailure),
}

// ─── Reducers ────────────────────────────────────────────────────────────────

/// Reduce a client command into state mutation + effects. The command's
/// `oneshot::Sender` is returned so the outer loop can deliver the result; the
/// reducer itself stays pure over IO.
pub fn reduce_command(state: &mut SmState, cmd: StateMachineCommand) -> CommandOutcome {
    match cmd {
        StateMachineCommand::GetStatus { reply } => {
            let status = state.status.clone().map(|mut status| {
                status.scheduled_start = state.scheduled_start();
                status
            });
            CommandOutcome::reply_status(reply, status.ok_or(SmError::Disconnected))
        }
        StateMachineCommand::GetCurrentCook { reply } => {
            CommandOutcome::reply_current_cook(reply, Ok(state.current_cook.clone()))
        }
        StateMachineCommand::GetRecipes { reply } => {
            CommandOutcome::reply_recipes(reply, Ok(state.recipes.clone()), Vec::new())
        }
        StateMachineCommand::GetHistory { reply } => {
            CommandOutcome::reply_history(reply, Ok(state.history.clone()))
        }
        StateMachineCommand::RefreshRecipes { reply } => {
            let effects = vec![SmEffect::Store(StoreCommand::RefreshRecipes)];
            CommandOutcome::reply_recipes(reply, Ok(state.recipes.clone()), effects)
        }
        StateMachineCommand::StartCook { recipe_id, reply } => {
            let (result, effects) = start_cook(state, &recipe_id);
            CommandOutcome::reply_unit_with_effects(reply, result, effects)
        }
        StateMachineCommand::StartManualCook {
            title,
            stages,
            reply,
        } => {
            let (result, effects) = start_manual_cook(state, title, stages);
            CommandOutcome::reply_unit_with_effects(reply, result, effects)
        }
        StateMachineCommand::StopCook { reply } => {
            let (result, effects) = stop_cook(state);
            CommandOutcome::reply_unit_with_effects(reply, result, effects)
        }
        StateMachineCommand::LinkCurrentCook {
            recipe_id,
            title,
            reply,
        } => {
            let (result, effects) = link_current_cook(state, recipe_id, title);
            CommandOutcome::reply_unit_with_effects(reply, result, effects)
        }
        StateMachineCommand::ScheduleStart {
            at,
            cook,
            replace,
            reply,
        } => {
            let (result, effects) = schedule_start(state, at, cook, replace);
            CommandOutcome::reply_scheduled(reply, result, effects)
        }
        StateMachineCommand::GetScheduledStart { reply } => {
            CommandOutcome::reply_scheduled(reply, Ok(state.scheduled_start()), Vec::new())
        }
        StateMachineCommand::CancelScheduledStart { reply } => {
            let effects = match state.scheduled.take() {
                Some(scheduled) => {
                    info!(target: "sm", at = %scheduled.at, "scheduled cook cancelled");
                    scheduled_start_changed(None)
                }
                None => Vec::new(),
            };
            CommandOutcome::reply_unit_with_effects(reply, Ok(()), effects)
        }
        StateMachineCommand::StartScheduledNow { reply } => {
            let (result, effects) = match start_scheduled(state) {
                Ok(effects) => (Ok(()), effects),
                Err(Blocked::Wait(e) | Blocked::Fail(e)) => (Err(e), Vec::new()),
            };
            CommandOutcome::reply_unit_with_effects(reply, result, effects)
        }
        // Server-side only: nothing goes to the oven.
        StateMachineCommand::Control {
            request: ControlRequest::AtEnd { off },
            reply,
        } => {
            let (result, effects) = match set_turn_off_at_end(state, off) {
                Ok(effect) => (Ok(()), vec![effect, SmEffect::PublishReadModel]),
                Err(e) => (Err(e), Vec::new()),
            };
            CommandOutcome::reply_unit_with_effects(reply, result, effects)
        }
        StateMachineCommand::Control { request, reply } => {
            let (result, effects) = match control(state, &request) {
                Ok(controls) => {
                    info!(target: "sm", request = ?request, "sending control");
                    if let Some(after) = after_preheat(state, &controls) {
                        state.after_preheat = Some(after);
                    }
                    // In order, each tracked under its own name so that a
                    // failure says which part failed.
                    let mut effects = Vec::with_capacity(controls.len());
                    for (name, control) in controls {
                        let descale = matches!(control, OvenControl::StartDescale);
                        let effect = send_control(state, name, control);
                        if let (true, SmEffect::Ws(WsCommand::Control { request_id, .. })) =
                            (descale, &effect)
                        {
                            state.descale_sent = Some((request_id.clone(), Instant::now()));
                        }
                        effects.push(effect);
                    }
                    (Ok(()), effects)
                }
                Err(e) => (Err(e), Vec::new()),
            };
            CommandOutcome::reply_unit_with_effects(reply, result, effects)
        }
    }
}

/// Reduce an external event into state mutation + effects. No replies here —
/// events originate from the WS / store processors, not client calls.
pub fn reduce_event(state: &mut SmState, evt: StateMachineEvent) -> Vec<SmEffect> {
    match evt {
        StateMachineEvent::Ws(event) => reduce_ws_event(state, event),
        StateMachineEvent::Store(event) => reduce_store_event(state, event),
        StateMachineEvent::Tick(kind) => match kind {
            crate::runtime::types::TickKind::CurrentCookRefresh => {
                if matches!(
                    state.lifecycle,
                    Lifecycle::Cooking | Lifecycle::StartPending
                ) {
                    vec![fetch_current_cook(state, CurrentCookReason::Periodic)]
                } else {
                    Vec::new()
                }
            }
            crate::runtime::types::TickKind::RecipesRefresh => {
                vec![SmEffect::Store(StoreCommand::RefreshRecipes)]
            }
            crate::runtime::types::TickKind::HistoryRefresh => {
                vec![SmEffect::Store(StoreCommand::RefreshHistory {
                    reason: HistoryReason::Periodic,
                })]
            }
            crate::runtime::types::TickKind::PendingTimeout => Vec::new(),
            crate::runtime::types::TickKind::ScheduledStart => {
                run_scheduled_start(state, jiff::Timestamp::now())
            }
        },
    }
}

fn fetch_current_cook(state: &SmState, reason: CurrentCookReason) -> SmEffect {
    // While a start is pending, the oven's cook is the one being replaced:
    // passing it would have the local store record that cook in place of
    // the one just started.
    let oven_cook = match state.lifecycle {
        Lifecycle::StartPending => None,
        _ => state.oven_cook.clone(),
    };
    SmEffect::Store(StoreCommand::FetchCurrentCook { reason, oven_cook })
}

// ─── Client-command transitions ──────────────────────────────────────────────

fn link_current_cook(
    state: &mut SmState,
    recipe_id: String,
    title: String,
) -> (Result<(), SmError>, Vec<SmEffect>) {
    let Some(cook) = state.current_cook.as_mut() else {
        return (Err(SmError::NotCooking), Vec::new());
    };
    cook.recipe_id = Some(recipe_id.clone());
    cook.recipe_title = title.clone();
    let effects = vec![
        SmEffect::Store(StoreCommand::LinkCookToRecipe { recipe_id, title }),
        SmEffect::PublishReadModel,
    ];
    (Ok(()), effects)
}

fn start_cook(state: &mut SmState, recipe_id: &str) -> (Result<(), SmError>, Vec<SmEffect>) {
    // Guardrails: connected + known cooker id + recipe resolvable.
    if state.connectivity.cooker_id().is_none() {
        return (Err(SmError::Disconnected), Vec::new());
    }

    let recipe = match state.recipes.iter().find(|r| r.id == recipe_id).cloned() {
        Some(r) => r,
        None => return (Err(SmError::RecipeNotFound(recipe_id.into())), Vec::new()),
    };
    let from = StartedFrom::Recipe(recipe.id.clone());
    start(state, recipe, from)
}

/// Start a cook from stages given with the request. The caller has checked
/// them (`local_store::normalize`).
fn start_manual_cook(
    state: &mut SmState,
    title: String,
    stages: Vec<Stage>,
) -> (Result<(), SmError>, Vec<SmEffect>) {
    if state.connectivity.cooker_id().is_none() {
        return (Err(SmError::Disconnected), Vec::new());
    }
    let cook_stage_count = stages.iter().filter(|s| s.kind != "preheat").count();
    let recipe = Recipe {
        id: format!("manual-{}", Uuid::new_v4().simple()),
        title: title.clone(),
        stage_count: cook_stage_count,
        stages,
        source: Default::default(),
    };
    let from = StartedFrom::Manual {
        title,
        cook_stage_count,
    };
    start(state, recipe, from)
}

fn start(
    state: &mut SmState,
    mut recipe: Recipe,
    from: StartedFrom,
) -> (Result<(), SmError>, Vec<SmEffect>) {
    // A start ends the oven's descale program, as a stop would.
    if state.descaling() {
        return (
            Err(SmError::Conflict(
                "the oven is descaling; start the cook once it's done".into(),
            )),
            Vec::new(),
        );
    }
    crate::recipe::rewrite_preheat_stage_ids(&mut recipe.stages);
    // The IDs the oven will report the stages by, which the cook's extras
    // are kept under.
    for stage in &mut recipe.stages {
        stage.id = Some(crate::protocol::stages::normalize_stage_id_for_ws(
            stage.id.as_deref(),
        ));
    }

    // Placeholder request-id tracking: the real WS processor will allocate the
    // request id when it serializes the command.
    let request_id = Uuid::new_v4().to_string();

    state.pending.start = Some(PendingStart {
        request_id: request_id.clone(),
        first_stage_id: recipe.stages.first().and_then(|s| s.id.clone()),
    });
    state.set_lifecycle(Lifecycle::StartPending, TransitionOrigin::LocalCommand);

    // Seed current_cook locally so start-next-stage works before the
    // Firestore round-trip completes. The Firestore fetch (triggered on
    // ApoState cooking / ack) will overwrite with the authoritative record.
    let total_stage_count = recipe.stages.len();
    state.current_cook = Some(CurrentCook {
        recipe_title: recipe.title.clone(),
        recipe_id: from.recipe_id().map(String::from),
        started_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| format!("local-{}", d.as_secs()))
            .unwrap_or_else(|_| "local".into()),
        stages: recipe.stages.clone(),
        cook_stage_count: recipe.stage_count,
        total_stage_count,
    });

    let cook_id = format!("ios-{}", uuid::Uuid::new_v4());
    let extras = CookExtras::from_stages(&recipe.stages);
    let effects = vec![
        SmEffect::Ws(WsCommand::SendStart {
            request_id,
            cook_id: cook_id.clone(),
            recipe_id: recipe.id.clone(),
            stages: recipe.stages.clone(),
        }),
        SmEffect::Store(StoreCommand::PatchCookRecipeRef {
            cook_id,
            from,
            extras,
        }),
    ];

    (Ok(()), effects)
}

// ─── Scheduled starts ────────────────────────────────────────────────────────

/// Set `cook` to start at `at`. The caller has worked out `at` (see
/// [`crate::schedule::resolve`]) and checked a manual cook's stages. The
/// oven needn't be connected: it only has to be by `at`.
fn schedule_start(
    state: &mut SmState,
    at: jiff::Timestamp,
    cook: ScheduledCook,
    replace: bool,
) -> (Result<Option<ScheduledStart>, SmError>, Vec<SmEffect>) {
    if !state.local {
        return (
            Err(SmError::Unsupported(
                "scheduled starts are only available in local mode".into(),
            )),
            Vec::new(),
        );
    }
    if let (Some(existing), false) = (state.scheduled_start(), replace) {
        return (
            Err(SmError::Conflict(format!(
                "{} is already set to start at {}; cancel it first",
                existing.title, existing.at
            ))),
            Vec::new(),
        );
    }
    // The descale screen can't be left remotely, so the start would fail.
    if state.descaling() {
        return (
            Err(SmError::Conflict(
                "the oven is descaling; schedule the cook once it's done".into(),
            )),
            Vec::new(),
        );
    }
    if let ScheduledCook::Recipe { recipe_id } = &cook {
        if !state.recipes.iter().any(|r| &r.id == recipe_id) {
            return (Err(SmError::RecipeNotFound(recipe_id.clone())), Vec::new());
        }
    }
    let scheduled = Scheduled { at, cook };
    info!(target: "sm", at = %at, cook = ?scheduled.cook, "cook scheduled");
    state.scheduled = Some(scheduled.clone());
    (
        Ok(state.scheduled_start()),
        scheduled_start_changed(Some(scheduled)),
    )
}

/// Keep the scheduled cook (or its absence) and tell the clients.
fn scheduled_start_changed(scheduled: Option<Scheduled>) -> Vec<SmEffect> {
    vec![
        SmEffect::Store(StoreCommand::SaveScheduledStart { scheduled }),
        SmEffect::PublishReadModel,
    ]
}

/// Why the scheduled cook can't start now.
#[derive(Debug)]
enum Blocked {
    /// Not yet, but it may soon: the oven is away, or busy starting or
    /// stopping a cook.
    Wait(SmError),
    /// Not at all: the oven is cooking something else, or the recipe is
    /// gone.
    Fail(SmError),
}

/// On the scheduled-start tick: start the scheduled cook if its time has
/// come. One that can't start is dropped with a `command_failed`, at once
/// if it never could and after [`crate::schedule::GRACE`] if it's waiting
/// for the oven. A cook already cooking, or a descale, is never replaced.
fn run_scheduled_start(state: &mut SmState, now: jiff::Timestamp) -> Vec<SmEffect> {
    let Some(at) = state.scheduled.as_ref().map(|s| s.at) else {
        return Vec::new();
    };
    if now < at {
        return Vec::new();
    }
    let reason = match start_scheduled(state) {
        Ok(effects) => return effects,
        Err(Blocked::Wait(e)) if now <= at + crate::schedule::GRACE => {
            debug!(target: "sm", reason = %e, "scheduled cook waiting");
            return Vec::new();
        }
        Err(Blocked::Wait(e)) => format!("it couldn't start within 10 minutes of its time: {e}"),
        Err(Blocked::Fail(e)) => e.to_string(),
    };
    let title = state.scheduled_start().map(|s| s.title).unwrap_or_default();
    warn!(target: "sm", title, reason, "scheduled cook didn't start; dropping it");
    state.scheduled = None;
    let mut effects = scheduled_start_changed(None);
    effects.push(command_failed(
        "scheduled_start",
        &format!("{title} didn't start: {reason}"),
    ));
    effects
}

/// Start the scheduled cook and drop it, if the oven can take it now.
fn start_scheduled(state: &mut SmState) -> Result<Vec<SmEffect>, Blocked> {
    let Some(scheduled) = state.scheduled.clone() else {
        return Err(Blocked::Fail(SmError::Conflict(
            "no cook is scheduled".into(),
        )));
    };
    if state.connectivity.cooker_id().is_none() {
        return Err(Blocked::Wait(SmError::Disconnected));
    }
    let Some(status) = &state.status else {
        return Err(Blocked::Wait(SmError::Disconnected));
    };
    if status.is_cooking() {
        return Err(Blocked::Fail(SmError::Conflict(
            "the oven was already cooking".into(),
        )));
    }
    // Not a cook, but a start would end it.
    if state.descaling() {
        return Err(Blocked::Fail(SmError::Conflict(
            "the oven was descaling".into(),
        )));
    }
    if state.lifecycle != Lifecycle::Idle {
        return Err(Blocked::Wait(SmError::Conflict(
            "the oven is busy starting or stopping a cook".into(),
        )));
    }
    let (result, mut effects) = match scheduled.cook {
        ScheduledCook::Recipe { recipe_id } => {
            if !state.recipes_loaded {
                return Err(Blocked::Wait(SmError::Conflict(
                    "the recipes haven't been read yet".into(),
                )));
            }
            start_cook(state, &recipe_id)
        }
        ScheduledCook::Manual { title, stages } => start_manual_cook(state, title, stages),
    };
    result.map_err(Blocked::Fail)?;
    info!(target: "sm", at = %scheduled.at, "starting the scheduled cook");
    state.scheduled = None;
    effects.extend(scheduled_start_changed(None));
    Ok(effects)
}

/// What a control request sends to the oven: commands in the order they go,
/// each with the name it's tracked under, which a `command_failed` event
/// reports. Most requests send one command, under the request's own name.
///
/// During a preheat, the `SET_*` commands for the running preheat go first,
/// named e.g. `"temperature (preheat)"`, then the stage update under the
/// request's name. The oven acks an `UPDATE_COOK_STAGES` without applying it
/// to the preheat it's running (APO v1, firmware 2.1.16), so the update alone
/// would only take effect when the next stage starts.
type Controls = Vec<(&'static str, OvenControl)>;

/// One command, under the request's own name.
fn one(request: &ControlRequest, control: OvenControl) -> Controls {
    vec![(request.name(), control)]
}

/// Turn a client's control request into commands for the oven.
///
/// While a preheat runs, the oven copies the first `SET_*` onto the paired
/// cook stage, so changes to the stages go out as `UPDATE_COOK_STAGES`
/// instead: a temperature edits the preheat itself, and a timer the cook
/// stage after it (a preheat has no timer of its own; the oven shows the
/// next stage's). Because the oven doesn't apply that update to the running
/// preheat, the change also goes to it as `SET_*` commands, sent first and
/// built here from the same values as the update (see [`Controls`]).
fn control(state: &SmState, request: &ControlRequest) -> Result<Controls, SmError> {
    if !state.local {
        return Err(SmError::Unsupported(
            "only available in local mode; Anova's cloud refuses or doesn't relay it".into(),
        ));
    }
    if state.connectivity.cooker_id().is_none() {
        return Err(SmError::Disconnected);
    }
    match request {
        ControlRequest::Lamp { on } => return Ok(one(request, OvenControl::SetLamp { on: *on })),
        ControlRequest::TemperatureUnit { unit } => {
            return Ok(one(
                request,
                OvenControl::SetTemperatureUnit { unit: unit.clone() },
            ))
        }
        // Only from idle: the oven would drop a running cook for it. That
        // includes a cook just sent (`StartPending`) that the oven hasn't
        // reported yet, and a scheduled one: the descale screen can't be
        // left remotely, so the scheduled start would fail.
        ControlRequest::Descale => {
            let status = state.status.as_ref().ok_or(SmError::Disconnected)?;
            return if state.descaling() {
                Err(SmError::Conflict("the oven is already descaling".into()))
            } else if status.is_cooking() || state.lifecycle != Lifecycle::Idle {
                Err(SmError::Conflict(
                    "stop the cook before starting a descale".into(),
                ))
            } else if state.scheduled.is_some() {
                Err(SmError::Conflict(
                    "cancel the scheduled cook before starting a descale".into(),
                ))
            } else {
                Ok(one(request, OvenControl::StartDescale))
            };
        }
        _ => {}
    }

    let status = state
        .status
        .as_ref()
        .filter(|s| s.is_cooking())
        .ok_or(SmError::NotCooking)?;
    let cook = state.oven_cook.as_ref().ok_or(SmError::NotCooking)?;
    let active = status
        .active_stage_index
        .filter(|i| *i < cook.raw_stages.len())
        .ok_or_else(|| SmError::Conflict("the oven hasn't reported its active stage".into()))?;
    let in_preheat = cook.stages.get(active).is_some_and(|s| s.kind == "preheat");

    match request {
        ControlRequest::NextStage => {
            let next = cook
                .stages
                .get(active + 1)
                .ok_or_else(|| SmError::Conflict("the active stage is the last one".into()))?;
            let stage_id = next
                .id
                .clone()
                .ok_or_else(|| SmError::Conflict("the next stage has no id".into()))?;
            Ok(one(request, OvenControl::StartStage { stage_id }))
        }
        // The running preheat gets the setpoint now, and the stage update
        // keeps it for the rest of the preheat. The stage after keeps its own.
        ControlRequest::Temperature { celsius } if in_preheat => Ok(vec![
            (
                "temperature (preheat)",
                OvenControl::SetTemperatureBulbs {
                    mode: status.temperature_bulbs_mode.clone(),
                    celsius: *celsius,
                },
            ),
            (
                request.name(),
                edit_stages(cook, active..=active, |s| {
                    stages::with_temperature(s, *celsius)
                }),
            ),
        ]),
        ControlRequest::Temperature { celsius } => Ok(one(
            request,
            OvenControl::SetTemperatureBulbs {
                mode: status.temperature_bulbs_mode.clone(),
                celsius: *celsius,
            },
        )),
        ControlRequest::Timer { secs } if in_preheat => {
            if active + 1 >= cook.raw_stages.len() {
                return Err(SmError::Conflict(
                    "a preheat with no stage after it has no timer to set".into(),
                ));
            }
            // Only a stage update: the running preheat has no timer to change.
            Ok(one(
                request,
                edit_stages(cook, active + 1..=active + 1, |s| {
                    stages::with_timer(s, *secs)
                }),
            ))
        }
        ControlRequest::Timer { secs } => Ok(one(request, OvenControl::SetTimer { secs: *secs })),
        // During a preheat, elements, steam and mode go to the running
        // preheat as `SET_*` commands, and the stage update carries them on
        // in the preheat and the stage after it, which the oven moves to when
        // the preheat ends. Changing only the preheat would undo the change
        // at that point.
        ControlRequest::Elements { top, rear, bottom } => {
            let now = OvenControl::SetHeatingElements {
                payload: stages::heating_elements_payload(*top, *rear, *bottom),
            };
            if in_preheat {
                Ok(vec![
                    ("elements (preheat)", now),
                    (
                        request.name(),
                        edit_stages(cook, active..=active + 1, |s| {
                            stages::with_elements(s, *top, *rear, *bottom)
                        }),
                    ),
                ])
            } else {
                Ok(one(request, now))
            }
        }
        ControlRequest::Steam { pct } => {
            // Wet-bulb (sous vide) cooking reads the wet bulb, which needs
            // steam to keep its wick wet.
            let wet = status.temperature_bulbs_mode == "wet"
                || (in_preheat
                    && cook.raw_stages[active..]
                        .iter()
                        .take(2)
                        .any(stages::is_wet_bulb));
            if *pct <= 0.0 && wet {
                return Err(SmError::Conflict(
                    "a wet-bulb (sous vide) cook needs steam; switch to dry first".into(),
                ));
            }
            // In the steam mode of the bulb the oven is running on.
            let now = OvenControl::SetSteamGenerators {
                payload: stages::steam_generators_payload(&status.temperature_bulbs_mode, *pct),
            };
            if in_preheat {
                Ok(vec![
                    ("steam (preheat)", now),
                    (
                        request.name(),
                        edit_stages(cook, active..=active + 1, |s| stages::with_steam(s, *pct)),
                    ),
                ])
            } else {
                Ok(one(request, now))
            }
        }
        ControlRequest::Mode { mode, celsius } => {
            let current = if status.temperature_bulbs_mode == "wet" {
                status.wet_target_temperature_c
            } else {
                status.target_temperature_c
            };
            let range = stages::bulb_range_c(mode);
            if let Some(c) = celsius.filter(|c| !range.contains(c)) {
                return Err(SmError::Conflict(format!(
                    "{mode} bulb takes {}–{} °C, not {c}",
                    range.start(),
                    range.end()
                )));
            }
            // During a preheat, the preheat and the stage after it.
            let edited = active..=(active + 1).min(cook.raw_stages.len() - 1);
            // The wet bulb needs steam (see Steam above), so it isn't
            // switched on with the generators off.
            let steam_off = if in_preheat {
                cook.raw_stages[edited.clone()]
                    .iter()
                    .any(|s| stages::stage_steam_pct(s) <= 0.0)
            } else {
                status.steam_generator_mode == "idle"
            };
            if mode == "wet" && steam_off {
                return Err(SmError::Conflict(
                    "a wet-bulb (sous vide) cook needs steam; turn steam on first".into(),
                ));
            }
            // No setpoint sent: keep the current one, brought into the new
            // mode's range (dry at 180 °C → wet at 100 °C).
            let keep = |c: f32| c.clamp(*range.start(), *range.end());
            let no_setpoint =
                || SmError::Conflict("no setpoint to keep; send one, e.g. `wet 65`".into());
            if in_preheat {
                // Each stage keeps its own setpoint unless one was sent:
                // the preheat's isn't the cook stage's.
                let setpoints = cook.raw_stages[edited.clone()]
                    .iter()
                    .map(|s| {
                        celsius
                            .or(stages::stage_setpoint_c(s))
                            .or(current)
                            .map(keep)
                    })
                    .collect::<Option<Vec<f32>>>()
                    .ok_or_else(no_setpoint)?;
                let mut raw = cook.raw_stages.clone();
                for (stage, c) in raw[edited].iter_mut().zip(&setpoints) {
                    *stage = stages::with_bulbs_mode(stage, mode, *c);
                }
                // The running preheat gets the new bulb at its setpoint, and,
                // if the bulb changed with steam on, the steam its edited
                // stage now has (dry → wet runs at the wet bulb's humidity,
                // not the old steam percentage).
                let preheat = &cook.raw_stages[active];
                let old_mode = if stages::is_wet_bulb(preheat) {
                    "wet"
                } else {
                    "dry"
                };
                let mut controls = vec![(
                    "mode (preheat)",
                    OvenControl::SetTemperatureBulbs {
                        mode: mode.clone(),
                        celsius: setpoints[0],
                    },
                )];
                let steam = stages::stage_steam_pct(preheat);
                if let Some(pct) = (steam > 0.0)
                    .then(|| stages::switched_steam_pct(old_mode, mode, Some(steam)))
                    .flatten()
                {
                    controls.push((
                        "mode (preheat steam)",
                        OvenControl::SetSteamGenerators {
                            payload: stages::steam_generators_payload(mode, pct),
                        },
                    ));
                }
                controls.push((request.name(), update_cook_stages(&raw)));
                Ok(controls)
            } else {
                let celsius = celsius.or(current.map(keep)).ok_or_else(no_setpoint)?;
                let mut controls = one(
                    request,
                    OvenControl::SetTemperatureBulbs {
                        mode: mode.clone(),
                        celsius,
                    },
                );
                // Steam on and the bulb switched: the steam moves to the new
                // bulb's steam mode, as a preheat's does, or the cook would
                // run dry bulb on relative humidity (or wet on a steam
                // percentage). Dry → wet doesn't need the old number, so it
                // goes even if the oven hasn't reported one.
                if status.steam_generator_mode != "idle" {
                    if let Some(pct) = stages::switched_steam_pct(
                        &status.temperature_bulbs_mode,
                        mode,
                        status.steam_target_pct,
                    ) {
                        controls.push((
                            "mode (steam)",
                            OvenControl::SetSteamGenerators {
                                payload: stages::steam_generators_payload(mode, pct),
                            },
                        ));
                    }
                }
                Ok(controls)
            }
        }
        ControlRequest::AtEnd { .. } => {
            unreachable!("handled by set_turn_off_at_end")
        }
        ControlRequest::Lamp { .. }
        | ControlRequest::TemperatureUnit { .. }
        | ControlRequest::Descale => {
            unreachable!("handled above")
        }
    }
}

/// When `controls` set the running preheat's temperature: what the stage
/// after it is to run, from the stage update sent with it.
fn after_preheat(state: &SmState, controls: &Controls) -> Option<AfterPreheat> {
    let sets_preheat = controls.iter().any(|(name, c)| {
        name.ends_with("(preheat)") && matches!(c, OvenControl::SetTemperatureBulbs { .. })
    });
    if !sets_preheat {
        return None;
    }
    let stages = controls.iter().find_map(|(_, c)| match c {
        OvenControl::UpdateCookStages { stages } => Some(stages),
        _ => None,
    })?;
    let stage_index = state.status.as_ref()?.active_stage_index? + 1;
    let next = stages.get(stage_index)?;
    Some(AfterPreheat {
        cook_id: state.oven_cook.as_ref()?.cook_id.clone(),
        stage_index,
        mode: if stages::is_wet_bulb(next) {
            "wet"
        } else {
            "dry"
        }
        .into(),
        celsius: stages::stage_setpoint_c(next)?,
    })
}

/// Once the stage after an edited preheat starts, put its own bulb and
/// setpoint back if the oven carried the preheat's over (see
/// [`AfterPreheat`]). Forgotten once that stage starts, or the cook ends or
/// changes.
fn restore_after_preheat(state: &mut SmState, status: &OvenStatus) -> Vec<SmEffect> {
    let Some(after) = state.after_preheat.clone() else {
        return Vec::new();
    };
    let same_cook = state
        .oven_cook
        .as_ref()
        .is_some_and(|c| c.cook_id == after.cook_id);
    match status.active_stage_index {
        // Still in the preheat.
        Some(i) if i < after.stage_index && same_cook && status.is_cooking() => return Vec::new(),
        Some(i) if i == after.stage_index && same_cook && status.is_cooking() => {}
        _ => {
            state.after_preheat = None;
            return Vec::new();
        }
    }
    state.after_preheat = None;
    let target = if status.temperature_bulbs_mode == "wet" {
        status.wet_target_temperature_c
    } else {
        status.target_temperature_c
    };
    if status.temperature_bulbs_mode == after.mode
        && target.is_some_and(|t| (t - after.celsius).abs() < 0.5)
    {
        return Vec::new();
    }
    info!(
        target: "sm",
        stage = after.stage_index,
        mode = %after.mode,
        celsius = after.celsius,
        "putting back the setpoint the preheat carried over"
    );
    vec![send_control(
        state,
        "temperature (after preheat)",
        OvenControl::SetTemperatureBulbs {
            mode: after.mode,
            celsius: after.celsius,
        },
    )]
}

/// Set the running cook's turn-off-at-end, kept on its last stage as a start
/// sets it, and have the store journal it.
fn set_turn_off_at_end(state: &mut SmState, off: bool) -> Result<SmEffect, SmError> {
    if !state.local {
        return Err(SmError::Unsupported(
            "only available in local mode; the server stops the cook itself".into(),
        ));
    }
    let oven_cook = state
        .oven_cook
        .as_ref()
        .filter(|_| state.status.as_ref().is_some_and(|s| s.is_cooking()))
        .ok_or(SmError::NotCooking)?;
    let cook_id = oven_cook.cook_id.clone();
    if state.current_cook.is_none() {
        return Err(SmError::NotCooking);
    }
    // Once the stop is on its way, the cook ends either way.
    if state.lifecycle == Lifecycle::StopPending
        || state.turned_off.as_deref() == Some(cook_id.as_str())
    {
        return Err(SmError::Conflict(
            "the cook has ended and the oven is being turned off".into(),
        ));
    }
    // As for a recipe: only a last stage that ends by itself (a timer or
    // the probe) can turn the oven off. A duration alone isn't a timer: the
    // oven can send one with the timer off.
    let ends_by_itself = oven_cook.stages.last().is_some_and(|s| {
        s.kind != "preheat" && (crate::cook_progress::timer_on(s) || s.probe_added == Some(true))
    });
    if off && !ends_by_itself {
        return Err(SmError::Conflict(
            "turning the oven off needs a last stage that ends on a timer or the probe".into(),
        ));
    }
    state.at_end_choice = Some((cook_id.clone(), off));
    apply_at_end_choice(state);
    info!(target: "sm", off, cook_id = %cook_id, "turn off at end set");
    Ok(SmEffect::Store(StoreCommand::SetTurnOffAtEnd {
        cook_id,
        off,
    }))
}

/// Put the mid-cook "at the end" choice on the current cook's last stage,
/// where a start puts it, if it's for the cook the oven is running.
fn apply_at_end_choice(state: &mut SmState) {
    let (Some((cook_id, off)), Some(oven_cook), Some(cook)) = (
        &state.at_end_choice,
        &state.oven_cook,
        state.current_cook.as_mut(),
    ) else {
        return;
    };
    if &oven_cook.cook_id != cook_id {
        return;
    }
    if let Some(last) = cook.stages.last_mut() {
        last.turn_off_at_end = off.then_some(true);
    }
}

/// Send `control` to the oven, tracked under `name` until it's acked.
fn send_control(state: &mut SmState, name: &'static str, control: OvenControl) -> SmEffect {
    let request_id = Uuid::new_v4().to_string();
    debug!(target: "sm", request_id = %request_id, control = name, "control sent");
    let controls = &mut state.pending.controls;
    controls.push((request_id.clone(), name));
    if controls.len() > MAX_PENDING_CONTROLS {
        controls.remove(0);
    }
    SmEffect::Ws(WsCommand::Control {
        request_id,
        control,
    })
}

/// The cook's stages with `edit` applied to those in `range` (any past the
/// last stage are skipped), as one `CMD_APO_UPDATE_COOK_STAGES`.
fn edit_stages(
    cook: &OvenCook,
    range: std::ops::RangeInclusive<usize>,
    edit: impl Fn(&serde_json::Value) -> serde_json::Value,
) -> OvenControl {
    let mut raw = cook.raw_stages.clone();
    for stage in raw.iter_mut().skip(*range.start()).take(range.count()) {
        *stage = edit(stage);
    }
    update_cook_stages(&raw)
}

fn update_cook_stages(raw: &[serde_json::Value]) -> OvenControl {
    OvenControl::UpdateCookStages {
        stages: raw
            .iter()
            .map(crate::protocol::stages::for_update)
            .collect(),
    }
}

fn stop_cook(state: &mut SmState) -> (Result<(), SmError>, Vec<SmEffect>) {
    if matches!(state.lifecycle, Lifecycle::Idle) {
        return (Err(SmError::NotCooking), Vec::new());
    }
    let status_says_idle = state
        .status
        .as_ref()
        .map(|s| !s.is_cooking())
        .unwrap_or(false);
    if status_says_idle {
        return (Err(SmError::NotCooking), Vec::new());
    }
    if state.connectivity.cooker_id().is_none() {
        return (Err(SmError::Disconnected), Vec::new());
    }

    let mut effects = Vec::new();
    // The lamp goes off with the oven. Before the stop: the oven ignores
    // `SET_LAMP` once it's idle.
    if state.local && state.status.as_ref().is_some_and(|s| s.lamp_on) {
        effects.push(send_control(
            state,
            "lamp",
            OvenControl::SetLamp { on: false },
        ));
    }

    let request_id = Uuid::new_v4().to_string();
    state.pending.stop = Some(PendingStop {
        request_id: request_id.clone(),
    });
    state.set_lifecycle(Lifecycle::StopPending, TransitionOrigin::LocalCommand);
    effects.push(SmEffect::Ws(WsCommand::SendStop { request_id }));

    (Ok(()), effects)
}

/// Local mode: stop a cook whose recipe says to turn the oven off once its
/// last stage ends, as pressing Stop would. The stage has ended when the
/// oven says the cook is done (its timer ran out) or, for a probe stage,
/// when the probe reaches its target.
fn turn_off_when_done(state: &mut SmState) -> Vec<SmEffect> {
    if !state.local || state.lifecycle != Lifecycle::Cooking {
        return Vec::new();
    }
    let (Some(status), Some(oven_cook), Some(cook)) =
        (&state.status, &state.oven_cook, &state.current_cook)
    else {
        return Vec::new();
    };
    if !cook
        .stages
        .last()
        .is_some_and(|s| s.turn_off_at_end == Some(true))
        || state.turned_off.as_deref() == Some(oven_cook.cook_id.as_str())
    {
        return Vec::new();
    }
    let Some(last) = oven_cook.stages.len().checked_sub(1) else {
        return Vec::new();
    };
    if status.active_stage_index != Some(last) {
        return Vec::new();
    }
    let stage = &oven_cook.stages[last];
    let probe_done = stage.probe_added == Some(true)
        && matches!(
            (status.probe_temperature_c, status.probe_target_temperature_c.or(stage.probe_target_c)),
            (Some(current), Some(target)) if current >= target
        );
    if !status.cook_done && !probe_done {
        return Vec::new();
    }

    info!(target: "sm", cook_id = %oven_cook.cook_id, probe_done, "cook done; turning the oven off");
    state.turned_off = Some(oven_cook.cook_id.clone());
    match stop_cook(state) {
        (Ok(()), effects) => effects,
        (Err(e), _) => {
            warn!(target: "sm", error = %e, "couldn't turn the oven off");
            Vec::new()
        }
    }
}

// ─── External-event transitions ──────────────────────────────────────────────

fn reduce_ws_event(state: &mut SmState, event: WsEvent) -> Vec<SmEffect> {
    match event {
        WsEvent::Connected => {
            // Preserve existing cooker id if already known.
            let cooker = match &state.connectivity {
                Connectivity::Connected { cooker_id } => cooker_id.clone(),
                Connectivity::Disconnected => None,
            };
            state.connectivity = Connectivity::Connected { cooker_id: cooker };
            Vec::new()
        }
        WsEvent::Disconnected => {
            state.connectivity = Connectivity::Disconnected;
            state.descale_sent = None;
            Vec::new()
        }
        WsEvent::CookerDiscovered { cooker_id } => {
            state.connectivity = Connectivity::Connected {
                cooker_id: Some(cooker_id),
            };
            Vec::new()
        }
        WsEvent::ApoState { status, cook } => {
            // First, so a store that keeps history itself has recorded an
            // ended cook before any history refresh below. Not while a start
            // is pending: the oven's cook (or its idleness) is about to be
            // replaced, and would end the cook just started.
            let report = (state.lifecycle != Lifecycle::StartPending).then(|| {
                SmEffect::Store(StoreCommand::OvenReported {
                    oven_cook: cook.clone(),
                })
            });
            state.oven_cook = cook;
            let mut status = status;
            let settled = settle_preheat(state, &mut status, Instant::now());
            let mut effects = apply_apo_state(state, status);
            effects.extend(settled);
            if let Some(report) = report {
                effects.insert(0, report);
            }
            effects
        }
        WsEvent::CommandAck { request_id, status } => {
            apply_command_ack(state, &request_id, &status)
        }
        WsEvent::ParseError { detail } => {
            warn!(target: "sm", detail = %detail, "ws parse error");
            Vec::new()
        }
    }
}

fn apply_apo_state(state: &mut SmState, status: OvenStatus) -> Vec<SmEffect> {
    let prev_cooking = state
        .status
        .as_ref()
        .map(|s| s.is_cooking())
        .unwrap_or(false);
    let prev_timer = state.status.as_ref().map(|s| s.timer_total_secs);
    let seen_before = state.status.is_some();
    let is_cooking = status.is_cooking();
    let timer = status.timer_total_secs;

    let mut effects: Vec<SmEffect> = Vec::new();

    // Idle -> cooking (local start confirmed or external start).
    if is_cooking && !prev_cooking {
        let reason = if seen_before {
            CurrentCookReason::WsIdleToCooking
        } else {
            CurrentCookReason::WsConnectedCookingState
        };
        let origin = match state.lifecycle {
            Lifecycle::StartPending => TransitionOrigin::AckConfirmed,
            _ => {
                if seen_before {
                    TransitionOrigin::WsExternal
                } else {
                    TransitionOrigin::StartupSync
                }
            }
        };
        state.pending.start = None;
        state.set_lifecycle(Lifecycle::Cooking, origin);

        // The lamp comes on with the oven, whatever its lamp preference.
        // Not for a cook already running when the server first sees it: the
        // lamp may have been turned off since.
        if state.local && seen_before && !status.lamp_on {
            effects.push(send_control(
                state,
                "lamp",
                OvenControl::SetLamp { on: true },
            ));
        }

        // After leaving StartPending: the oven was idle, so its cook is the
        // new one, not one being replaced.
        effects.push(fetch_current_cook(state, reason));
        effects.push(SmEffect::Store(StoreCommand::RefreshHistory {
            reason: HistoryReason::WsIdleToCooking,
        }));
    }

    // Cooking -> idle (local stop confirmed, external stop, or completion).
    if !is_cooking && prev_cooking {
        effects.push(SmEffect::Store(StoreCommand::RefreshHistory {
            reason: HistoryReason::WsCookToIdle,
        }));
        let origin = match state.lifecycle {
            Lifecycle::StopPending => TransitionOrigin::AckConfirmed,
            _ => TransitionOrigin::WsExternal,
        };
        state.pending.stop = None;
        state.current_cook = None;
        state.set_lifecycle(Lifecycle::Idle, origin);
    }

    // Stage transition while continuously cooking.
    if is_cooking && prev_cooking {
        if let Some(prev) = prev_timer {
            if prev != timer {
                effects.push(fetch_current_cook(
                    state,
                    CurrentCookReason::WsStageTransition,
                ));
            }
        }
    }

    // Reconcile any lingering StartPending when ApoState now says idle — the
    // start failed silently; roll back.
    if !is_cooking && matches!(state.lifecycle, Lifecycle::StartPending) {
        state.pending.start = None;
        state.set_lifecycle(Lifecycle::Idle, TransitionOrigin::TimeoutRecovery);
    }

    // Stale-cook reconcile: a settled-idle oven must not carry a current cook.
    // The cooking->idle edge above clears it, but that edge is only observed
    // if the server saw the prior cooking frame. Anova's Firestore currentCook
    // lingers after a cook ends, so if we never saw the edge (e.g. restart or
    // WS reconnect while already idle, or a silently-failed start rolled back
    // to Idle) a fetched-but-stale record would otherwise persist here and
    // drive phantom cook-progress.
    if !is_cooking && matches!(state.lifecycle, Lifecycle::Idle) {
        state.current_cook = None;
    }

    // Once the oven reports the descale, its status guards it.
    if status.is_descaling() {
        state.descale_sent = None;
    }
    effects.extend(restore_after_preheat(state, &status));
    state.status = Some(status);
    effects.extend(turn_off_when_done(state));
    effects.push(SmEffect::PublishReadModel);
    effects
}

/// Local mode: treat a preheat that has stalled just short of its setpoint
/// as reached. The oven ends a preheat only at the setpoint itself, and at
/// low temperatures (90°F for proofing) its controller can settle a degree
/// or two below and stay there. Once the temperature has been within
/// [`SmState::preheat_tolerance_c`] for [`PREHEAT_SETTLE_WINDOW`], the
/// server does what the oven would have: starts the next stage, or, when
/// that stage waits for the user, sets `stage_transition_pending_user_action`
/// on `status` (and every later report of this preheat) so the cook shows as
/// waiting. The oven keeps heating towards the setpoint meanwhile.
///
/// A preheat with no stage after it is left to the oven.
fn settle_preheat(state: &mut SmState, status: &mut OvenStatus, now: Instant) -> Vec<SmEffect> {
    let preheat = match (&state.oven_cook, status.active_stage_index) {
        (Some(cook), Some(i)) if state.local && status.is_cooking() => cook
            .stages
            .get(i)
            .filter(|s| s.kind == "preheat")
            .zip(cook.stages.get(i + 1))
            .and_then(|(preheat, next)| Some((preheat.id.clone()?, preheat.temperature_c, next))),
        _ => None,
    };
    let Some((stage_id, target, next)) = preheat else {
        state.preheat_watch = None;
        return Vec::new();
    };
    let next_waits = next.user_action_required == Some(true);
    let next_id = next.id.clone();

    let watch = match &mut state.preheat_watch {
        Some(w) if w.stage_id == stage_id => w,
        slot => slot.insert(PreheatWatch {
            stage_id,
            near_since: None,
            reached: false,
        }),
    };
    // The oven got there itself.
    if status.stage_transition_pending_user_action {
        watch.reached = true;
        return Vec::new();
    }
    if watch.reached {
        if next_waits {
            status.stage_transition_pending_user_action = true;
        }
        return Vec::new();
    }

    let current = status.current_temperature_c();
    if current < target - state.preheat_tolerance_c {
        watch.near_since = None;
        return Vec::new();
    }
    let since = *watch.near_since.get_or_insert(now);
    if now.duration_since(since) < PREHEAT_SETTLE_WINDOW {
        return Vec::new();
    }
    watch.reached = true;
    info!(
        target: "sm",
        stage_id = %watch.stage_id,
        current,
        target,
        next_waits,
        "preheat settled within tolerance; treating it as reached"
    );
    if next_waits {
        status.stage_transition_pending_user_action = true;
        return Vec::new();
    }
    match next_id {
        Some(stage_id) => vec![send_control(
            state,
            "next_stage",
            OvenControl::StartStage { stage_id },
        )],
        None => {
            warn!(target: "sm", "the stage after the preheat has no id; leaving it to the oven");
            Vec::new()
        }
    }
}

fn apply_command_ack(state: &mut SmState, request_id: &str, status: &str) -> Vec<SmEffect> {
    let ok = status.eq_ignore_ascii_case("ok");

    // Start ack: on ok, trigger a current-cook refresh and wait for ApoState
    // to confirm the cook is active. The oven starts the first stage from the
    // CMD_APO_START payload; sending CMD_APO_START_STAGE for stage 0 causes a
    // protocol error on current firmware.
    if let Some(pending) = state.pending.start.as_ref() {
        if pending.request_id == request_id {
            if ok {
                state.last_origin = Some(TransitionOrigin::AckConfirmed);
                // In local mode the ack comes from the oven's own state, sent
                // just before it, so a start that replaced a running cook (no
                // idle -> cooking edge to resolve it) is confirmed here.
                let cooking = state.status.as_ref().is_some_and(|s| s.is_cooking());
                if state.local && cooking {
                    state.pending.start = None;
                    state.set_lifecycle(Lifecycle::Cooking, TransitionOrigin::AckConfirmed);
                }
                // Otherwise StartPending remains until ApoState confirms cooking.
                return vec![fetch_current_cook(
                    state,
                    CurrentCookReason::StartCommandAccepted,
                )];
            } else {
                state.pending.start = None;
                state.set_lifecycle(Lifecycle::Idle, TransitionOrigin::TimeoutRecovery);
                return vec![command_failed("start", status)];
            }
        }
    }

    if let Some(pending) = state.pending.stop.as_ref() {
        if pending.request_id == request_id && !ok {
            state.pending.stop = None;
            // On negative stop ack, fall back to Cooking and let ApoState
            // reconcile if the oven actually stopped.
            state.set_lifecycle(Lifecycle::Cooking, TransitionOrigin::TimeoutRecovery);
            return vec![command_failed("stop", status)];
        }
    }

    // Acked or refused, the oven's state now shows what it did.
    if state
        .descale_sent
        .as_ref()
        .is_some_and(|(id, _)| id == request_id)
    {
        state.descale_sent = None;
    }

    let controls = &mut state.pending.controls;
    if let Some(i) = controls.iter().position(|(id, _)| id == request_id) {
        let (_, name) = controls.remove(i);
        if !ok {
            // Nothing to roll back: the next state shows what the oven did.
            warn!(target: "sm", request_id, status, control = name, "oven control failed");
            return vec![command_failed(name, status)];
        }
    }
    Vec::new()
}

fn command_failed(command: &str, reason: &str) -> SmEffect {
    SmEffect::CommandFailed(CommandFailure {
        command: command.to_string(),
        reason: reason.to_string(),
    })
}

fn reduce_store_event(state: &mut SmState, event: StoreEvent) -> Vec<SmEffect> {
    match event {
        StoreEvent::RecipesRefreshed(Ok(recipes)) => {
            state.recipes = recipes;
            state.recipes_loaded = true;
            vec![SmEffect::PublishReadModel]
        }
        StoreEvent::RecipesRefreshed(Err(e)) => {
            warn!(target: "sm", error = %e, "recipes refresh failed");
            Vec::new()
        }
        StoreEvent::HistoryRefreshed(Ok(history)) => {
            state.history = history;
            vec![SmEffect::PublishReadModel]
        }
        StoreEvent::HistoryRefreshed(Err(e)) => {
            warn!(target: "sm", error = %e, "history refresh failed");
            Vec::new()
        }
        StoreEvent::CurrentCookFetched {
            result: Ok(cook), ..
        } => {
            state.current_cook = cook;
            // The journal may predate a choice made since.
            apply_at_end_choice(state);
            vec![SmEffect::PublishReadModel]
        }
        StoreEvent::CurrentCookFetched {
            result: Err(StoreError::Unsupported),
            reason,
        } => {
            debug!(target: "sm", reason = ?reason, "store doesn't track the current cook; keeping ours");
            Vec::new()
        }
        StoreEvent::CurrentCookFetched {
            result: Err(e),
            reason,
        } => {
            warn!(target: "sm", reason = ?reason, error = %e, "current-cook fetch failed");
            Vec::new()
        }
        StoreEvent::RecipeRefPatched {
            result: Ok(()),
            cook_id,
            recipe_id,
        } => {
            info!(target: "sm", cook_id = %cook_id, recipe_id = ?recipe_id, "recipe ref patched");
            vec![fetch_current_cook(
                state,
                CurrentCookReason::StartCommandAccepted,
            )]
        }
        StoreEvent::RecipeRefPatched { result: Err(e), .. } => {
            warn!(target: "sm", error = %e, "recipe ref patch failed");
            Vec::new()
        }
        StoreEvent::ManualCookTitleResolved {
            result: Ok(Some((title, id))),
            cook_key,
        } => {
            if let Some(ref mut cook) = state.current_cook {
                // Heuristic: only update if the cook looks like the same one.
                if cook.started_at == cook_key && cook.recipe_title == "[manual]" {
                    cook.recipe_title = title;
                    if cook.recipe_id.is_none() {
                        cook.recipe_id = Some(id);
                    }
                }
            }
            vec![SmEffect::PublishReadModel]
        }
        StoreEvent::ManualCookTitleResolved { .. } => Vec::new(),
        StoreEvent::TurnOffAtEndSaved { result: Ok(()), .. } => Vec::new(),
        // The choice holds for this run, but a restart would lose it.
        StoreEvent::TurnOffAtEndSaved {
            result: Err(e),
            cook_id,
        } => {
            warn!(target: "sm", cook_id = %cook_id, error = %e, "turn off at end not saved");
            vec![command_failed(
                "at_end",
                &format!("not saved, so a restart would forget it: {e}"),
            )]
        }
    }
}

// ─── Command outcome helper ──────────────────────────────────────────────────

/// A command reducer returns both the reply sender (with its typed result)
/// *and* any external effects. The outer loop dispatches these separately.
pub struct CommandOutcome {
    pub reply: ReplyChannel,
    pub effects: Vec<SmEffect>,
}

#[allow(clippy::large_enum_variant)]
pub enum ReplyChannel {
    Status(
        oneshot::Sender<Result<OvenStatus, SmError>>,
        Result<OvenStatus, SmError>,
    ),
    CurrentCook(
        oneshot::Sender<Result<Option<CurrentCook>, SmError>>,
        Result<Option<CurrentCook>, SmError>,
    ),
    Recipes(
        oneshot::Sender<Result<Vec<Recipe>, SmError>>,
        Result<Vec<Recipe>, SmError>,
    ),
    History(
        oneshot::Sender<Result<Vec<HistoryEntry>, SmError>>,
        Result<Vec<HistoryEntry>, SmError>,
    ),
    Unit(oneshot::Sender<Result<(), SmError>>, Result<(), SmError>),
    Scheduled(
        oneshot::Sender<Result<Option<ScheduledStart>, SmError>>,
        Result<Option<ScheduledStart>, SmError>,
    ),
}

impl CommandOutcome {
    fn reply_status(
        tx: oneshot::Sender<Result<OvenStatus, SmError>>,
        result: Result<OvenStatus, SmError>,
    ) -> Self {
        Self {
            reply: ReplyChannel::Status(tx, result),
            effects: Vec::new(),
        }
    }
    fn reply_current_cook(
        tx: oneshot::Sender<Result<Option<CurrentCook>, SmError>>,
        result: Result<Option<CurrentCook>, SmError>,
    ) -> Self {
        Self {
            reply: ReplyChannel::CurrentCook(tx, result),
            effects: Vec::new(),
        }
    }
    fn reply_recipes(
        tx: oneshot::Sender<Result<Vec<Recipe>, SmError>>,
        result: Result<Vec<Recipe>, SmError>,
        effects: Vec<SmEffect>,
    ) -> Self {
        Self {
            reply: ReplyChannel::Recipes(tx, result),
            effects,
        }
    }
    fn reply_history(
        tx: oneshot::Sender<Result<Vec<HistoryEntry>, SmError>>,
        result: Result<Vec<HistoryEntry>, SmError>,
    ) -> Self {
        Self {
            reply: ReplyChannel::History(tx, result),
            effects: Vec::new(),
        }
    }
    fn reply_unit_with_effects(
        tx: oneshot::Sender<Result<(), SmError>>,
        result: Result<(), SmError>,
        effects: Vec<SmEffect>,
    ) -> Self {
        Self {
            reply: ReplyChannel::Unit(tx, result),
            effects,
        }
    }

    fn reply_scheduled(
        tx: oneshot::Sender<Result<Option<ScheduledStart>, SmError>>,
        result: Result<Option<ScheduledStart>, SmError>,
        effects: Vec<SmEffect>,
    ) -> Self {
        Self {
            reply: ReplyChannel::Scheduled(tx, result),
            effects,
        }
    }

    pub fn deliver(self) -> Vec<SmEffect> {
        match self.reply {
            ReplyChannel::Status(tx, r) => {
                let _ = tx.send(r);
            }
            ReplyChannel::CurrentCook(tx, r) => {
                let _ = tx.send(r);
            }
            ReplyChannel::Recipes(tx, r) => {
                let _ = tx.send(r);
            }
            ReplyChannel::History(tx, r) => {
                let _ = tx.send(r);
            }
            ReplyChannel::Unit(tx, r) => {
                let _ = tx.send(r);
            }
            ReplyChannel::Scheduled(tx, r) => {
                let _ = tx.send(r);
            }
        }
        self.effects
    }
}

// ─── Processor loop ──────────────────────────────────────────────────────────

pub struct StateMachineProcessor {
    pub cmd_rx: mpsc::Receiver<StateMachineCommand>,
    pub evt_rx: mpsc::Receiver<StateMachineEvent>,
    pub ws_tx: mpsc::Sender<WsCommand>,
    pub store_tx: mpsc::Sender<StoreCommand>,
    pub read_model_tx: watch::Sender<ReadModel>,
    /// Failed commands, for whoever listens (the MQTT processor). Sending
    /// with no listener is fine.
    pub failures_tx: broadcast::Sender<CommandFailure>,
    state: SmState,
}

impl StateMachineProcessor {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cmd_rx: mpsc::Receiver<StateMachineCommand>,
        evt_rx: mpsc::Receiver<StateMachineEvent>,
        ws_tx: mpsc::Sender<WsCommand>,
        store_tx: mpsc::Sender<StoreCommand>,
        read_model_tx: watch::Sender<ReadModel>,
        failures_tx: broadcast::Sender<CommandFailure>,
        local: bool,
        preheat_tolerance_c: f32,
    ) -> Self {
        Self {
            cmd_rx,
            evt_rx,
            ws_tx,
            store_tx,
            read_model_tx,
            failures_tx,
            state: SmState {
                local,
                preheat_tolerance_c,
                ..SmState::new()
            },
        }
    }

    /// Start with the scheduled cook kept from before a restart.
    pub fn with_scheduled_start(mut self, scheduled: Option<Scheduled>) -> Self {
        if let Some(scheduled) = &scheduled {
            info!(target: "sm", at = %scheduled.at, "scheduled cook kept from before the restart");
        }
        self.state.scheduled = scheduled;
        self
    }

    pub async fn run(mut self) {
        info!(target: "sm", "state machine processor running");
        loop {
            tokio::select! {
                Some(cmd) = self.cmd_rx.recv() => {
                    let outcome = reduce_command(&mut self.state, cmd);
                    let effects = outcome.deliver();
                    self.dispatch(effects).await;
                }
                Some(evt) = self.evt_rx.recv() => {
                    let effects = reduce_event(&mut self.state, evt);
                    self.dispatch(effects).await;
                }
                else => break,
            }
        }
    }

    async fn dispatch(&self, effects: Vec<SmEffect>) {
        for effect in effects {
            match effect {
                SmEffect::Ws(cmd) => {
                    if let Err(e) = self.ws_tx.send(cmd).await {
                        warn!(target: "sm", error = %e, "ws channel closed");
                    }
                }
                SmEffect::Store(cmd) => {
                    if let Err(e) = self.store_tx.send(cmd).await {
                        warn!(target: "sm", error = %e, "store channel closed");
                    }
                }
                SmEffect::PublishReadModel => {
                    let _ = self.read_model_tx.send(self.state.to_read_model());
                }
                SmEffect::CommandFailed(failure) => {
                    let _ = self.failures_tx.send(failure);
                }
            }
        }
    }
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use anova_oven_api::Stage;

    fn oven_status(mode: &str, timer_total_secs: u64) -> OvenStatus {
        OvenStatus {
            mode: mode.into(),
            temperature_unit: "F".into(),
            temperature_c: 25.0,
            target_temperature_c: None,
            temperature_bulbs_mode: "dry".into(),
            dry_top_temperature_c: 25.0,
            dry_bottom_temperature_c: 25.0,
            wet_bulb_temperature_c: 25.0,
            probe_temperature_c: None,
            probe_target_temperature_c: None,
            wet_target_temperature_c: None,
            timer_current_secs: 0,
            timer_total_secs,
            timer_mode: if timer_total_secs > 0 {
                "running".into()
            } else {
                "idle".into()
            },
            steam_pct: 0.0,
            steam_target_pct: None,
            steam_generator_mode: "idle".into(),
            boiler_celsius: 25.0,
            boiler_watts: 0.0,
            boiler_descale_required: false,
            faults: Default::default(),
            wet_bulb_dose_failed: false,
            firmware_version: None,
            evaporator_celsius: 25.0,
            evaporator_watts: 0.0,
            fan_speed: 0,
            heating_element_top_on: false,
            heating_element_top_watts: 0.0,
            heating_element_rear_on: false,
            heating_element_rear_watts: 0.0,
            heating_element_bottom_on: false,
            heating_element_bottom_watts: 0.0,
            lamp_on: false,
            lamp_preference: "on".into(),
            vent_open: false,
            door_open: false,
            water_tank_empty: false,
            active_stage_index: None,
            active_stage_id: None,
            cook_done: false,
            cook_id: None,
            stage_transition_pending_user_action: false,
            cook_progress: None,
            upstream: None,
            scheduled_start: None,
        }
    }

    fn stage(
        id: Option<&str>,
        kind: &str,
        user_action_required: bool,
        duration: Option<u64>,
    ) -> Stage {
        Stage {
            id: id.map(Into::into),
            kind: kind.into(),
            temperature_c: 180.0,
            temperature_bulbs_mode: Some("dry".into()),
            duration_secs: duration,
            timer_added: Some(duration.is_some()),
            probe_added: Some(false),
            probe_target_c: None,
            steam_pct: 0.0,
            fan_speed: 75,
            user_action_required: Some(user_action_required),
            rack_position: Some(3),
            heating_element_top: Some(true),
            heating_element_rear: Some(true),
            heating_element_bottom: Some(true),
            vent_open: Some(false),
            title: None,
            turn_off_at_end: None,
            prompt: None,
        }
    }

    fn cook(stages: Vec<Stage>) -> CurrentCook {
        let total = stages.len();
        CurrentCook {
            recipe_id: None,
            recipe_title: "[manual]".into(),
            started_at: "2026-04-17T00:00:00Z".into(),
            cook_stage_count: total,
            total_stage_count: total,
            stages,
        }
    }

    fn effect_ws(effects: &[SmEffect]) -> Option<&WsCommand> {
        effects.iter().find_map(|e| match e {
            SmEffect::Ws(c) => Some(c),
            _ => None,
        })
    }

    fn store_cmds(effects: &[SmEffect]) -> Vec<&StoreCommand> {
        effects
            .iter()
            .filter_map(|e| match e {
                SmEffect::Store(c) => Some(c),
                _ => None,
            })
            .collect()
    }

    // 1. idle -> cooking triggers current-cook + history refresh effects.
    #[test]
    fn idle_to_cooking_triggers_refresh_effects() {
        let mut state = SmState::new();
        // Seed a prior idle status so `seen_before=true` path is taken.
        let _ = apply_apo_state(&mut state, oven_status("idle", 0));
        let effects = apply_apo_state(&mut state, oven_status("cook", 1200));

        let fs = store_cmds(&effects);
        assert!(fs.iter().any(|c| matches!(
            c,
            StoreCommand::FetchCurrentCook {
                reason: CurrentCookReason::WsIdleToCooking,
                ..
            }
        )));
        assert!(fs.iter().any(|c| matches!(
            c,
            StoreCommand::RefreshHistory {
                reason: HistoryReason::WsIdleToCooking
            }
        )));
        assert_eq!(state.lifecycle, Lifecycle::Cooking);
    }

    // 2. cooking -> idle triggers history refresh effect + clears cook state.
    #[test]
    fn cooking_to_idle_triggers_history_refresh() {
        let mut state = SmState::new();
        state.current_cook = Some(cook(vec![stage(Some("s1"), "cook", false, Some(1200))]));
        let _ = apply_apo_state(&mut state, oven_status("cook", 1200));
        let effects = apply_apo_state(&mut state, oven_status("idle", 0));

        let fs = store_cmds(&effects);
        assert!(fs.iter().any(|c| matches!(
            c,
            StoreCommand::RefreshHistory {
                reason: HistoryReason::WsCookToIdle
            }
        )));
        assert_eq!(state.lifecycle, Lifecycle::Idle);
        assert!(state.current_cook.is_none());
    }

    // Stale current_cook is cleared on an idle ApoState even when the
    // cooking->idle edge was never observed (e.g. server restart / WS
    // reconnect while already idle) — the stale-cook reconcile.
    #[test]
    fn idle_apo_state_clears_stale_current_cook_without_edge() {
        let mut state = SmState::new();
        // Populated out-of-band, with no prior cooking status observed, so the
        // cooking->idle edge below will not fire — only the reconcile can.
        state.current_cook = Some(cook(vec![stage(Some("s1"), "cook", false, Some(1200))]));

        let _ = apply_apo_state(&mut state, oven_status("idle", 0));

        assert_eq!(state.lifecycle, Lifecycle::Idle);
        assert!(state.current_cook.is_none());
    }

    // 3. stop when idle -> NotCooking
    #[test]
    fn stop_rejects_when_idle() {
        let mut state = SmState::new();
        let (result, effects) = stop_cook(&mut state);
        assert!(matches!(result, Err(SmError::NotCooking)));
        assert!(effects.is_empty());
    }

    // A cook saved as a recipe becomes that recipe's, here and in the store.
    #[test]
    fn linking_the_cook_names_it_after_its_saved_recipe() {
        let mut state = SmState::new();
        state.current_cook = Some(cook(vec![stage(Some("s1"), "cook", false, None)]));
        let (result, effects) = link_current_cook(&mut state, "r9".into(), "Sunday roast".into());
        assert!(result.is_ok());
        let cook = state.current_cook.as_ref().unwrap();
        assert_eq!(cook.recipe_id.as_deref(), Some("r9"));
        assert_eq!(cook.recipe_title, "Sunday roast");
        assert!(matches!(
            store_cmds(&effects)[..],
            [StoreCommand::LinkCookToRecipe { recipe_id, .. }] if recipe_id == "r9"
        ));
    }

    #[test]
    fn linking_rejects_when_idle() {
        let mut state = SmState::new();
        let (result, effects) = link_current_cook(&mut state, "r9".into(), "Sunday roast".into());
        assert!(matches!(result, Err(SmError::NotCooking)));
        assert!(effects.is_empty());
    }

    // Start-pending to cooking on ApoState cooking.
    #[test]
    fn start_pending_resolves_on_apo_state_cooking() {
        let mut state = SmState::new();
        state.lifecycle = Lifecycle::StartPending;
        state.pending.start = Some(PendingStart {
            request_id: "r1".into(),
            first_stage_id: Some("s1".into()),
        });
        let _ = apply_apo_state(&mut state, oven_status("cook", 1200));
        assert_eq!(state.lifecycle, Lifecycle::Cooking);
        assert!(state.pending.start.is_none());
        assert!(matches!(
            state.last_origin,
            Some(TransitionOrigin::AckConfirmed)
        ));
    }

    // Start-pending ack with status=ok only triggers a current-cook refresh.
    #[test]
    fn start_ack_ok_triggers_current_cook_refresh() {
        let mut state = SmState::new();
        state.lifecycle = Lifecycle::StartPending;
        state.pending.start = Some(PendingStart {
            request_id: "r1".into(),
            first_stage_id: Some("s1".into()),
        });

        let effects = apply_command_ack(&mut state, "r1", "ok");
        assert!(effects.iter().any(|effect| matches!(
            effect,
            SmEffect::Store(StoreCommand::FetchCurrentCook {
                reason: CurrentCookReason::StartCommandAccepted,
                ..
            })
        )));
        // Lifecycle remains StartPending until ApoState says cooking.
        assert_eq!(state.lifecycle, Lifecycle::StartPending);
        // Pending tracker preserved so ApoState can match.
        assert!(state.pending.start.is_some());
    }

    // Non-matching request id ack is a no-op.
    #[test]
    fn command_ack_with_unknown_request_id_is_noop() {
        let mut state = SmState::new();
        state.lifecycle = Lifecycle::StartPending;
        state.pending.start = Some(PendingStart {
            request_id: "r1".into(),
            first_stage_id: Some("s1".into()),
        });

        let effects = apply_command_ack(&mut state, "other", "ok");
        assert!(effects.is_empty());
        assert_eq!(state.lifecycle, Lifecycle::StartPending);
        assert!(state.pending.start.is_some());
    }

    // Start-pending ack with error clears pending and rolls back to Idle.
    #[test]
    fn start_ack_error_rolls_back_to_idle() {
        let mut state = SmState::new();
        state.lifecycle = Lifecycle::StartPending;
        state.pending.start = Some(PendingStart {
            request_id: "r1".into(),
            first_stage_id: Some("s1".into()),
        });

        let effects = apply_command_ack(&mut state, "r1", "error");
        assert_eq!(
            failures(&effects),
            [("start".to_string(), "error".to_string())]
        );
        assert_eq!(state.lifecycle, Lifecycle::Idle);
        assert!(state.pending.start.is_none());
        assert!(matches!(
            state.last_origin,
            Some(TransitionOrigin::TimeoutRecovery)
        ));
    }

    fn recipe(stages: Vec<Stage>) -> Recipe {
        Recipe {
            id: "r".into(),
            title: "Recipe".into(),
            stage_count: stages.len(),
            stages,
            source: Default::default(),
        }
    }

    fn local_state() -> SmState {
        SmState {
            local: true,
            connectivity: Connectivity::Connected {
                cooker_id: Some("oven".into()),
            },
            ..SmState::new()
        }
    }

    #[test]
    fn local_start_ack_confirms_a_start_over_a_running_cook() {
        let mut state = local_state();
        let _ = apply_apo_state(&mut state, oven_status("cook", 600));
        state.recipes = vec![recipe(vec![stage(Some("s1"), "cook", false, Some(600))])];
        let (_, effects) = start_cook(&mut state, "r");
        let Some(WsCommand::SendStart { request_id, .. }) = effect_ws(&effects) else {
            panic!("expected a start");
        };
        let request_id = request_id.clone();
        assert_eq!(state.lifecycle, Lifecycle::StartPending);

        let _ = apply_command_ack(&mut state, &request_id, "ok");
        assert_eq!(state.lifecycle, Lifecycle::Cooking);
        assert!(state.pending.start.is_none());
    }

    #[test]
    fn a_manual_cook_starts_without_a_recipe_and_journals_its_title() {
        let mut state = local_state();
        let _ = apply_apo_state(&mut state, oven_status("idle", 0));
        let stages = vec![
            stage(Some("s1-preheat"), "preheat", false, None),
            stage(Some("s1"), "cook", false, Some(600)),
        ];
        let (result, effects) = start_manual_cook(&mut state, "Quick roast".into(), stages);
        assert!(result.is_ok());
        let Some(WsCommand::SendStart { stages, .. }) = effect_ws(&effects) else {
            panic!("expected a start");
        };
        assert_eq!(stages.len(), 2);
        let from = effects.iter().find_map(|e| match e {
            SmEffect::Store(StoreCommand::PatchCookRecipeRef { from, .. }) => Some(from.clone()),
            _ => None,
        });
        assert_eq!(
            from,
            Some(StartedFrom::Manual {
                title: "Quick roast".into(),
                cook_stage_count: 1
            })
        );
        let cook = state.current_cook.as_ref().unwrap();
        assert_eq!(cook.recipe_title, "Quick roast");
        assert_eq!(cook.recipe_id, None);
        assert_eq!(state.lifecycle, Lifecycle::StartPending);
    }

    fn oven_cook(cook_id: &str) -> OvenCook {
        OvenCook {
            cook_id: cook_id.into(),
            stages: vec![stage(Some("s1"), "cook", false, Some(600))],
            raw_stages: Vec::new(),
            seconds_elapsed: 0,
        }
    }

    /// A local-mode state cooking `stages` (kinds) on `active`, with the
    /// oven's raw stage JSON to match.
    fn cooking_on(kinds: &[&str], active: usize) -> SmState {
        let raw: Vec<serde_json::Value> = kinds
            .iter()
            .enumerate()
            .map(|(i, kind)| {
                serde_json::json!({
                    "id": format!("stage-{i}"),
                    "type": kind,
                    "title": format!("{kind} {i}"),
                    "userActionRequired": false,
                    "temperatureBulbs": { "mode": "dry", "dry": { "setpoint": { "celsius": 200, "fahrenheit": 392 } } },
                    "timer": { "initial": 600 },
                    "rackPosition": 2,
                })
            })
            .collect();
        let mut state = local_state();
        let mut status = oven_status("cook", 600);
        status.active_stage_index = Some(active);
        let _ = reduce_ws_event(
            &mut state,
            WsEvent::ApoState {
                status,
                cook: Some(OvenCook {
                    cook_id: "c".into(),
                    stages: raw
                        .iter()
                        .map(crate::protocol::stages::stage_from_json)
                        .collect(),
                    raw_stages: raw,
                    seconds_elapsed: 0,
                }),
            },
        );
        state
    }

    fn failures(effects: &[SmEffect]) -> Vec<(String, String)> {
        effects
            .iter()
            .filter_map(|e| match e {
                SmEffect::CommandFailed(f) => Some((f.command.clone(), f.reason.clone())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn failed_acks_are_announced_by_command() {
        let mut state = cooking_on(&["cook", "cook"], 0);
        let outcome = reduce_command(
            &mut state,
            StateMachineCommand::Control {
                request: ControlRequest::NextStage,
                reply: oneshot::channel().0,
            },
        );
        let effects = outcome.deliver();
        let Some(WsCommand::Control { request_id, .. }) = effect_ws(&effects) else {
            panic!("expected a control");
        };
        let request_id = request_id.clone();
        assert_eq!(
            failures(&apply_command_ack(&mut state, &request_id, "timeout")),
            [("next_stage".to_string(), "timeout".to_string())]
        );
        // Once only.
        assert!(failures(&apply_command_ack(&mut state, &request_id, "timeout")).is_empty());

        let (_, effects) = stop_cook(&mut state);
        let Some(WsCommand::SendStop { request_id }) = effect_ws(&effects) else {
            panic!("expected a stop");
        };
        let request_id = request_id.clone();
        assert_eq!(
            failures(&apply_command_ack(&mut state, &request_id, "disconnected")),
            [("stop".to_string(), "disconnected".to_string())]
        );
    }

    #[test]
    fn controls_are_refused_in_cloud_mode() {
        let mut state = cooking_on(&["cook"], 0);
        state.local = false;
        assert!(matches!(
            main_control(&state, &ControlRequest::Lamp { on: true }),
            Err(SmError::Unsupported(_))
        ));
    }

    #[test]
    fn next_stage_starts_the_following_stage_by_id() {
        let state = cooking_on(&["preheat", "cook"], 0);
        assert!(matches!(
            main_control(&state, &ControlRequest::NextStage),
            Ok(OvenControl::StartStage { stage_id }) if stage_id == "stage-1"
        ));
        let last = cooking_on(&["preheat", "cook"], 1);
        assert!(matches!(
            main_control(&last, &ControlRequest::NextStage),
            Err(SmError::Conflict(_))
        ));
    }

    #[test]
    fn stage_controls_need_a_cook() {
        let mut state = local_state();
        let _ = apply_apo_state(&mut state, oven_status("idle", 0));
        assert!(matches!(
            main_control(&state, &ControlRequest::Timer { secs: 60 }),
            Err(SmError::NotCooking)
        ));
        // The lamp and unit don't.
        assert!(main_control(&state, &ControlRequest::Lamp { on: true }).is_ok());
    }

    #[test]
    fn descale_starts_only_from_idle() {
        let mut state = local_state();
        assert!(matches!(
            main_control(&state, &ControlRequest::Descale),
            Err(SmError::Disconnected)
        ));
        let _ = apply_apo_state(&mut state, oven_status("idle", 0));
        assert!(matches!(
            main_control(&state, &ControlRequest::Descale),
            Ok(OvenControl::StartDescale)
        ));
        // A start sent but not yet reported: the oven still says idle.
        let mut starting = state.clone();
        starting.lifecycle = Lifecycle::StartPending;
        assert!(matches!(
            main_control(&starting, &ControlRequest::Descale),
            Err(SmError::Conflict(m)) if m.contains("stop the cook")
        ));
        let _ = apply_apo_state(&mut state, oven_status("descale", 0));
        assert!(matches!(
            main_control(&state, &ControlRequest::Descale),
            Err(SmError::Conflict(m)) if m.contains("already")
        ));
        let cooking = cooking_on(&["cook"], 0);
        assert!(matches!(
            main_control(&cooking, &ControlRequest::Descale),
            Err(SmError::Conflict(m)) if m.contains("stop the cook")
        ));
        let mut cloud = cooking_on(&["cook"], 0);
        cloud.local = false;
        assert!(matches!(
            main_control(&cloud, &ControlRequest::Descale),
            Err(SmError::Unsupported(_))
        ));
    }

    #[test]
    fn descale_waits_for_a_scheduled_cook() {
        let state = scheduled_state();
        assert!(matches!(
            main_control(&state, &ControlRequest::Descale),
            Err(SmError::Conflict(m)) if m.contains("scheduled")
        ));
    }

    #[test]
    fn cook_stage_edits_use_set_commands() {
        let state = cooking_on(&["preheat", "cook"], 1);
        assert!(matches!(
            main_control(&state, &ControlRequest::Timer { secs: 60 }),
            Ok(OvenControl::SetTimer { secs: 60 })
        ));
        assert!(matches!(
            main_control(&state, &ControlRequest::Temperature { celsius: 180.0 }),
            Ok(OvenControl::SetTemperatureBulbs { mode, celsius }) if mode == "dry" && celsius == 180.0
        ));
    }

    #[test]
    fn preheat_edits_go_out_as_a_stage_update() {
        let state = cooking_on(&["preheat", "cook"], 0);

        let Ok(OvenControl::UpdateCookStages { stages }) =
            main_control(&state, &ControlRequest::Temperature { celsius: 180.0 })
        else {
            panic!("expected an update");
        };
        // The preheat's own setpoint; the cook stage keeps its own.
        assert_eq!(
            stages[0]["temperatureBulbs"]["dry"]["setpoint"]["celsius"],
            180
        );
        assert_eq!(
            stages[1]["temperatureBulbs"]["dry"]["setpoint"]["celsius"],
            200
        );
        // Sent back as the oven had them, plus what the update format needs.
        assert_eq!(stages[0]["id"], "stage-0");
        assert_eq!(stages[0]["rackPosition"], 2);
        assert_eq!(stages[0]["stepType"], "stage");
        assert_eq!(stages[0]["stageTransitionType"], "automatic");

        let Ok(OvenControl::UpdateCookStages { stages }) =
            main_control(&state, &ControlRequest::Timer { secs: 90 })
        else {
            panic!("expected an update");
        };
        // The timer the oven shows during a preheat is the next stage's.
        assert_eq!(stages[1]["timer"]["initial"], 90);
        assert_eq!(stages[0]["timer"]["initial"], 600);
    }

    /// The command itself that `control` sends for `request` (during a
    /// preheat, the stage update).
    fn main_control(state: &SmState, request: &ControlRequest) -> Result<OvenControl, SmError> {
        control(state, request).map(|controls| {
            controls
                .into_iter()
                .find(|(name, _)| *name == request.name())
                .expect("the request's own command")
                .1
        })
    }

    /// What `control` sends to the running preheat for `request`: the
    /// commands named "… (preheat…)".
    fn preheat_controls(state: &SmState, request: ControlRequest) -> Vec<OvenControl> {
        control(state, &request)
            .expect("accepted")
            .into_iter()
            .filter(|(name, _)| name.contains("(preheat"))
            .map(|(_, c)| c)
            .collect()
    }

    /// The controls `reduce_command` sends for `request`, in order, with the
    /// name each is tracked under.
    fn sent_controls(
        state: &mut SmState,
        request: ControlRequest,
    ) -> Vec<(OvenControl, &'static str)> {
        let (reply, _rx) = oneshot::channel();
        let outcome = reduce_command(state, StateMachineCommand::Control { request, reply });
        let mut sent = Vec::new();
        for effect in outcome.effects {
            if let SmEffect::Ws(WsCommand::Control {
                request_id,
                control,
            }) = effect
            {
                let name = state
                    .pending
                    .controls
                    .iter()
                    .find(|(id, _)| *id == request_id)
                    .map(|(_, name)| *name)
                    .expect("tracked");
                sent.push((control, name));
            }
        }
        sent
    }

    /// `state` cooking on the wet bulb at 65 °C in every stage, with steam.
    fn on_the_wet_bulb(state: SmState) -> SmState {
        let mut state = with_steam_on(state);
        for raw in &mut state.oven_cook.as_mut().unwrap().raw_stages {
            *raw = stages::with_bulbs_mode(raw, "wet", 65.0);
        }
        let status = state.status.as_mut().unwrap();
        status.temperature_bulbs_mode = "wet".into();
        status.steam_generator_mode = "relative-humidity".into();
        state
    }

    #[test]
    fn preheat_edits_also_go_to_the_running_preheat() {
        let state = with_steam_on(cooking_on(&["preheat", "cook"], 0));
        assert!(matches!(
            preheat_controls(&state, ControlRequest::Temperature { celsius: 180.0 }).as_slice(),
            [OvenControl::SetTemperatureBulbs { mode, celsius }] if mode == "dry" && *celsius == 180.0
        ));
        assert!(matches!(
            preheat_controls(
                &state,
                ControlRequest::Elements {
                    top: true,
                    rear: false,
                    bottom: false
                }
            )
            .as_slice(),
            [OvenControl::SetHeatingElements { .. }]
        ));
        // A sent setpoint, within the wet bulb's range.
        assert!(matches!(
            preheat_controls(&state, ControlRequest::Mode { mode: "wet".into(), celsius: Some(70.0) }).as_slice(),
            [OvenControl::SetTemperatureBulbs { mode, celsius }, OvenControl::SetSteamGenerators { .. }]
                if mode == "wet" && *celsius == 70.0
        ));
        // The timer is the next stage's; the preheat has none to change.
        assert!(preheat_controls(&state, ControlRequest::Timer { secs: 90 }).is_empty());
    }

    #[test]
    fn steam_for_a_running_preheat_follows_its_bulb() {
        let dry = with_steam_on(cooking_on(&["preheat", "cook"], 0));
        let sent = preheat_controls(&dry, ControlRequest::Steam { pct: 40.0 });
        let [OvenControl::SetSteamGenerators { payload }] = sent.as_slice() else {
            panic!("expected one steam command");
        };
        assert_eq!(payload["mode"], "steam-percentage");
        assert_eq!(payload["steamPercentage"]["setpoint"], 40.0);

        // In a wet preheat the same request is a relative humidity, as in
        // the stage update sent with it.
        let wet = on_the_wet_bulb(cooking_on(&["preheat", "cook"], 0));
        let sent = preheat_controls(&wet, ControlRequest::Steam { pct: 40.0 });
        let [OvenControl::SetSteamGenerators { payload }] = sent.as_slice() else {
            panic!("expected one steam command");
        };
        assert_eq!(payload["mode"], "relative-humidity");
        assert_eq!(payload["relativeHumidity"]["setpoint"], 40.0);
        let stages = stage_update(&wet, ControlRequest::Steam { pct: 40.0 });
        assert_eq!(stages[0]["steamGenerators"]["mode"], "relative-humidity");
    }

    #[test]
    fn dry_to_wet_mid_preheat_sends_bulbs_steam_and_stages() {
        let mut state = with_steam_on(cooking_on(&["preheat", "cook"], 0));
        let sent = sent_controls(
            &mut state,
            ControlRequest::Mode {
                mode: "wet".into(),
                celsius: None,
            },
        );
        let [(OvenControl::SetTemperatureBulbs { mode, celsius }, bulbs_name), (OvenControl::SetSteamGenerators { payload }, steam_name), (OvenControl::UpdateCookStages { stages }, stages_name)] =
            sent.as_slice()
        else {
            panic!("expected bulbs, steam, then stages; got {sent:?}");
        };
        // No setpoint sent: the preheat's own, brought into the wet range.
        assert_eq!((mode.as_str(), *celsius), ("wet", 100.0));
        // The running preheat's steam is what its edited stage now has:
        // the wet bulb's humidity, not the old 30 % steam percentage.
        assert_eq!(payload["mode"], "relative-humidity");
        assert_eq!(
            payload["relativeHumidity"]["setpoint"],
            stages::WET_BULB_HUMIDITY_PCT
        );
        assert_eq!(&stages[0]["steamGenerators"], payload);
        assert_eq!(
            [*bulbs_name, *steam_name, *stages_name],
            ["mode (preheat)", "mode (preheat steam)", "mode"]
        );
    }

    #[test]
    fn wet_to_dry_mid_preheat_moves_the_running_steam_too() {
        let state = on_the_wet_bulb(cooking_on(&["preheat", "cook"], 0));
        let request = ControlRequest::Mode {
            mode: "dry".into(),
            celsius: Some(180.0),
        };
        let stages = stage_update(&state, request.clone());
        let sent = preheat_controls(&state, request);
        let [OvenControl::SetTemperatureBulbs { mode, .. }, OvenControl::SetSteamGenerators { payload }] =
            sent.as_slice()
        else {
            panic!("expected bulbs, then steam");
        };
        assert_eq!(mode, "dry");
        assert_eq!(payload["mode"], "steam-percentage");
        assert_eq!(&stages[0]["steamGenerators"], payload);
    }

    #[test]
    fn a_preheat_mode_change_without_steam_sends_no_steam() {
        let state = cooking_on(&["preheat", "cook"], 0);
        assert!(matches!(
            preheat_controls(
                &state,
                ControlRequest::Mode {
                    mode: "dry".into(),
                    celsius: Some(150.0)
                }
            )
            .as_slice(),
            [OvenControl::SetTemperatureBulbs { .. }]
        ));
    }

    #[test]
    fn a_preheat_mode_change_to_the_same_bulb_leaves_the_steam() {
        // Dry at 30 % steam, "switched" to dry at a new setpoint: the steam
        // is already in the right mode, so only the bulbs and the stages.
        let mut state = with_steam_on(cooking_on(&["preheat", "cook"], 0));
        let sent = sent_controls(
            &mut state,
            ControlRequest::Mode {
                mode: "dry".into(),
                celsius: Some(150.0),
            },
        );
        assert!(matches!(
            sent.as_slice(),
            [
                (OvenControl::SetTemperatureBulbs { .. }, "mode (preheat)"),
                (OvenControl::UpdateCookStages { .. }, "mode")
            ]
        ));
    }

    #[test]
    fn switched_steam_follows_the_new_bulb() {
        use stages::{switched_steam_pct, WET_BULB_HUMIDITY_PCT};
        assert_eq!(
            switched_steam_pct("dry", "wet", Some(30.0)),
            Some(WET_BULB_HUMIDITY_PCT)
        );
        // Dry → wet doesn't need the old number.
        assert_eq!(
            switched_steam_pct("dry", "wet", None),
            Some(WET_BULB_HUMIDITY_PCT)
        );
        assert_eq!(switched_steam_pct("wet", "dry", Some(80.0)), Some(80.0));
        assert_eq!(switched_steam_pct("wet", "dry", None), None);
        assert_eq!(switched_steam_pct("dry", "dry", Some(30.0)), None);
        assert_eq!(switched_steam_pct("wet", "wet", Some(100.0)), None);
    }

    #[test]
    fn cook_stage_edits_send_one_command() {
        for request in [
            ControlRequest::Temperature { celsius: 180.0 },
            ControlRequest::Steam { pct: 40.0 },
        ] {
            let mut state = with_steam_on(cooking_on(&["preheat", "cook"], 1));
            let sent = sent_controls(&mut state, request.clone());
            assert_eq!(sent.len(), 1, "{request:?}: {sent:?}");
            assert_eq!(sent[0].1, request.name());
        }
    }

    #[test]
    fn a_cook_stage_mode_switch_moves_the_steam_too() {
        // Dry at 30 % steam, switched to wet: bulbs, then the wet bulb's
        // humidity.
        let mut state = with_steam_on(cooking_on(&["cook"], 0));
        state.status.as_mut().unwrap().steam_target_pct = Some(30.0);
        let sent = sent_controls(
            &mut state,
            ControlRequest::Mode {
                mode: "wet".into(),
                celsius: Some(65.0),
            },
        );
        let [(OvenControl::SetTemperatureBulbs { mode, .. }, "mode"), (OvenControl::SetSteamGenerators { payload }, "mode (steam)")] =
            sent.as_slice()
        else {
            panic!("expected bulbs, then steam; got {sent:?}");
        };
        assert_eq!(mode, "wet");
        assert_eq!(payload["mode"], "relative-humidity");
        assert_eq!(
            payload["relativeHumidity"]["setpoint"],
            stages::WET_BULB_HUMIDITY_PCT
        );

        // Wet at 100 % RH, switched to dry: the number, as a percentage.
        let mut state = with_steam_on(cooking_on(&["cook"], 0));
        let status = state.status.as_mut().unwrap();
        status.temperature_bulbs_mode = "wet".into();
        status.steam_generator_mode = "relative-humidity".into();
        status.steam_target_pct = Some(100.0);
        let sent = sent_controls(
            &mut state,
            ControlRequest::Mode {
                mode: "dry".into(),
                celsius: Some(180.0),
            },
        );
        let [(OvenControl::SetTemperatureBulbs { .. }, "mode"), (OvenControl::SetSteamGenerators { payload }, "mode (steam)")] =
            sent.as_slice()
        else {
            panic!("expected bulbs, then steam; got {sent:?}");
        };
        assert_eq!(payload["mode"], "steam-percentage");
        assert_eq!(payload["steamPercentage"]["setpoint"], 100.0);
    }

    #[test]
    fn dry_to_wet_on_a_cook_stage_needs_no_reported_steam_target() {
        // Steam on, but the oven reported no setpoint for it.
        let mut state = with_steam_on(cooking_on(&["cook"], 0));
        state.status.as_mut().unwrap().steam_target_pct = None;
        let sent = sent_controls(
            &mut state,
            ControlRequest::Mode {
                mode: "wet".into(),
                celsius: Some(65.0),
            },
        );
        let [(OvenControl::SetTemperatureBulbs { .. }, "mode"), (OvenControl::SetSteamGenerators { payload }, "mode (steam)")] =
            sent.as_slice()
        else {
            panic!("expected bulbs, then steam; got {sent:?}");
        };
        assert_eq!(payload["mode"], "relative-humidity");
        assert_eq!(
            payload["relativeHumidity"]["setpoint"],
            stages::WET_BULB_HUMIDITY_PCT
        );
    }

    #[test]
    fn a_cook_stage_mode_change_sends_no_steam_unless_needed() {
        // Steam off: only the bulbs.
        let mut state = cooking_on(&["cook"], 0);
        let sent = sent_controls(
            &mut state,
            ControlRequest::Mode {
                mode: "dry".into(),
                celsius: Some(150.0),
            },
        );
        assert!(matches!(
            sent.as_slice(),
            [(OvenControl::SetTemperatureBulbs { .. }, "mode")]
        ));
        // Same bulb, steam on: the steam is already in the right mode.
        let mut state = with_steam_on(cooking_on(&["cook"], 0));
        state.status.as_mut().unwrap().steam_target_pct = Some(30.0);
        let sent = sent_controls(
            &mut state,
            ControlRequest::Mode {
                mode: "dry".into(),
                celsius: Some(150.0),
            },
        );
        assert!(matches!(
            sent.as_slice(),
            [(OvenControl::SetTemperatureBulbs { .. }, "mode")]
        ));
    }

    #[test]
    fn a_preheat_edit_sends_the_preheat_change_then_the_stages() {
        let mut state = with_steam_on(cooking_on(&["preheat", "cook"], 0));
        let sent = sent_controls(&mut state, ControlRequest::Temperature { celsius: 180.0 });
        assert!(matches!(
            sent.as_slice(),
            [
                (
                    OvenControl::SetTemperatureBulbs { .. },
                    "temperature (preheat)"
                ),
                (OvenControl::UpdateCookStages { .. }, "temperature")
            ]
        ));
    }

    /// `state`'s oven, reporting `stage` as running at `celsius` dry.
    fn report_stage(state: &mut SmState, stage: usize, celsius: f32) -> Vec<SmEffect> {
        let mut status = state.status.clone().unwrap();
        status.active_stage_index = Some(stage);
        status.temperature_bulbs_mode = "dry".into();
        status.target_temperature_c = Some(celsius);
        apply_apo_state(state, status)
    }

    fn sent_in(effects: &[SmEffect]) -> Vec<&OvenControl> {
        effects
            .iter()
            .filter_map(|e| match e {
                SmEffect::Ws(WsCommand::Control { control, .. }) => Some(control),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_preheat_temperature_is_not_carried_into_the_next_stage() {
        // Preheat and cook stage both at 200 °C; the preheat changed to 180.
        let mut state = cooking_on(&["preheat", "cook"], 0);
        sent_controls(&mut state, ControlRequest::Temperature { celsius: 180.0 });
        assert!(state.after_preheat.is_some());

        // Still preheating: nothing yet.
        assert!(sent_in(&report_stage(&mut state, 0, 180.0)).is_empty());
        assert!(state.after_preheat.is_some());

        // The cook stage starts at the preheat's 180: its own 200 goes back.
        let effects = report_stage(&mut state, 1, 180.0);
        assert!(matches!(
            sent_in(&effects).as_slice(),
            [OvenControl::SetTemperatureBulbs { mode, celsius }] if mode == "dry" && *celsius == 200.0
        ));
        let name = state.pending.controls.last().map(|(_, n)| *n);
        assert_eq!(name, Some("temperature (after preheat)"));
        assert!(state.after_preheat.is_none());
        // Only once.
        assert!(sent_in(&report_stage(&mut state, 1, 180.0)).is_empty());
    }

    #[test]
    fn a_next_stage_already_on_its_setpoint_is_left_alone() {
        let mut state = cooking_on(&["preheat", "cook"], 0);
        sent_controls(&mut state, ControlRequest::Temperature { celsius: 180.0 });
        assert!(sent_in(&report_stage(&mut state, 1, 200.0)).is_empty());
        assert!(state.after_preheat.is_none());
    }

    #[test]
    fn a_mode_switch_mid_preheat_keeps_the_next_stages_setpoint() {
        // Preheat at 220, cook stage at 80, both dry with steam; to wet with
        // no setpoint: the preheat runs wet 100, the cook stage wet 80.
        let mut state = with_steam_on(cooking_on(&["preheat", "cook"], 0));
        let raw = &mut state.oven_cook.as_mut().unwrap().raw_stages;
        raw[0] = stages::with_temperature(&raw[0], 220.0);
        raw[1] = stages::with_temperature(&raw[1], 80.0);
        sent_controls(
            &mut state,
            ControlRequest::Mode {
                mode: "wet".into(),
                celsius: None,
            },
        );
        let after = state.after_preheat.clone().expect("recorded");
        assert_eq!((after.mode.as_str(), after.celsius), ("wet", 80.0));
    }

    #[test]
    fn elements_and_timer_edits_record_nothing_to_restore() {
        let mut state = cooking_on(&["preheat", "cook"], 0);
        sent_controls(&mut state, ControlRequest::Timer { secs: 90 });
        sent_controls(
            &mut state,
            ControlRequest::Elements {
                top: true,
                rear: false,
                bottom: false,
            },
        );
        assert!(state.after_preheat.is_none());
    }

    #[test]
    fn a_stopped_cook_forgets_the_setpoint_to_restore() {
        let mut state = cooking_on(&["preheat", "cook"], 0);
        sent_controls(&mut state, ControlRequest::Temperature { celsius: 180.0 });
        let mut idle = state.status.clone().unwrap();
        idle.mode = "idle".into();
        idle.active_stage_index = None;
        let effects = apply_apo_state(&mut state, idle);
        assert!(state.after_preheat.is_none());
        assert!(!sent_in(&effects)
            .iter()
            .any(|c| matches!(c, OvenControl::SetTemperatureBulbs { .. })));
    }

    #[test]
    fn a_timer_during_a_preheat_sends_one_stage_update() {
        let mut state = cooking_on(&["preheat", "cook"], 0);
        let sent = sent_controls(&mut state, ControlRequest::Timer { secs: 90 });
        assert!(matches!(
            sent.as_slice(),
            [(OvenControl::UpdateCookStages { .. }, "timer")]
        ));
    }

    /// `state` with steam on: in every stage, and in the oven's status.
    fn with_steam_on(mut state: SmState) -> SmState {
        for raw in &mut state.oven_cook.as_mut().unwrap().raw_stages {
            *raw = stages::with_steam(raw, 30.0);
        }
        state.status.as_mut().unwrap().steam_generator_mode = "steam-percentage".into();
        state
    }

    fn stage_update(state: &SmState, request: ControlRequest) -> Vec<serde_json::Value> {
        match main_control(state, &request) {
            Ok(OvenControl::UpdateCookStages { stages }) => stages,
            other => panic!("expected a stage update, got {other:?}"),
        }
    }

    #[test]
    fn preheat_stage_edits_carry_into_the_stage_after() {
        let state = cooking_on(&["preheat", "cook", "cook"], 0);

        let stages = stage_update(
            &state,
            ControlRequest::Elements {
                top: false,
                rear: true,
                bottom: true,
            },
        );
        for s in &stages[..2] {
            assert_eq!(s["heatingElements"]["bottom"]["on"], true);
            assert_eq!(s["heatingElements"]["top"]["on"], false);
        }
        assert!(stages[2].get("heatingElements").is_none());

        let stages = stage_update(&state, ControlRequest::Steam { pct: 30.0 });
        for s in &stages[..2] {
            assert_eq!(s["steamGenerators"]["mode"], "steam-percentage");
            assert_eq!(s["steamGenerators"]["steamPercentage"]["setpoint"], 30.0);
        }
        assert!(stages[2].get("steamGenerators").is_none());

        // With that steam on, the switch to wet bulb.
        let mut state = state;
        state.oven_cook.as_mut().unwrap().raw_stages = stages;
        let stages = stage_update(
            &state,
            ControlRequest::Mode {
                mode: "wet".into(),
                celsius: Some(65.0),
            },
        );
        for s in &stages[..2] {
            assert_eq!(s["temperatureBulbs"]["mode"], "wet");
            assert_eq!(s["temperatureBulbs"]["wet"]["setpoint"]["celsius"], 65);
            assert_eq!(s["steamGenerators"]["mode"], "relative-humidity");
            assert_eq!(
                s["steamGenerators"]["relativeHumidity"]["setpoint"],
                stages::WET_BULB_HUMIDITY_PCT
            );
        }
        assert_eq!(stages[2]["temperatureBulbs"]["mode"], "dry");
    }

    #[test]
    fn a_preheat_mode_change_keeps_each_stages_own_setpoint() {
        let mut state = with_steam_on(cooking_on(&["preheat", "cook"], 0));
        let raw = &mut state.oven_cook.as_mut().unwrap().raw_stages;
        raw[0] = stages::with_temperature(&raw[0], 220.0);
        raw[1] = stages::with_temperature(&raw[1], 80.0);

        let stages = stage_update(
            &state,
            ControlRequest::Mode {
                mode: "dry".into(),
                celsius: None,
            },
        );
        assert_eq!(
            stages[0]["temperatureBulbs"]["dry"]["setpoint"]["celsius"],
            220
        );
        assert_eq!(
            stages[1]["temperatureBulbs"]["dry"]["setpoint"]["celsius"],
            80
        );

        // To wet bulb, each brought into its range.
        let stages = stage_update(
            &state,
            ControlRequest::Mode {
                mode: "wet".into(),
                celsius: None,
            },
        );
        assert_eq!(
            stages[0]["temperatureBulbs"]["wet"]["setpoint"]["celsius"],
            100
        );
        assert_eq!(
            stages[1]["temperatureBulbs"]["wet"]["setpoint"]["celsius"],
            80
        );
    }

    #[test]
    fn a_preheat_with_nothing_after_it_edits_only_itself() {
        let state = cooking_on(&["preheat"], 0);
        let stages = stage_update(&state, ControlRequest::Steam { pct: 30.0 });
        assert_eq!(stages.len(), 1);
        assert_eq!(stages[0]["steamGenerators"]["mode"], "steam-percentage");
    }

    #[test]
    fn mode_change_keeps_the_setpoint_within_the_new_mode() {
        let mut state = with_steam_on(cooking_on(&["cook"], 0));
        state.status.as_mut().unwrap().target_temperature_c = Some(180.0);
        // Dry at 180 °C, switched to wet with no setpoint: the most wet
        // bulb takes.
        assert!(matches!(
            main_control(&state, &ControlRequest::Mode { mode: "wet".into(), celsius: None }),
            Ok(OvenControl::SetTemperatureBulbs { mode, celsius }) if mode == "wet" && celsius == 100.0
        ));
        // An out-of-range setpoint that was asked for is refused.
        assert!(matches!(
            main_control(
                &state,
                &ControlRequest::Mode {
                    mode: "wet".into(),
                    celsius: Some(120.0)
                }
            ),
            Err(SmError::Conflict(_))
        ));
        assert!(matches!(
            main_control(&state, &ControlRequest::Mode { mode: "dry".into(), celsius: None }),
            Ok(OvenControl::SetTemperatureBulbs { mode, celsius }) if mode == "dry" && celsius == 180.0
        ));
    }

    #[test]
    fn steam_follows_the_bulb_mode_and_a_wet_cook_keeps_some() {
        let mut state = cooking_on(&["cook"], 0);
        let steam = |state: &SmState, pct| match main_control(state, &ControlRequest::Steam { pct })
        {
            Ok(OvenControl::SetSteamGenerators { payload }) => Ok(payload),
            Ok(other) => panic!("expected a steam command, got {other:?}"),
            Err(e) => Err(e),
        };
        let dry = steam(&state, 30.0).unwrap();
        assert_eq!(dry["mode"], "steam-percentage");
        assert_eq!(dry["steamPercentage"]["setpoint"], 30.0);
        assert_eq!(steam(&state, 0.0).unwrap()["mode"], "idle");

        // The oven was switched to wet bulb mid-cook: the stage JSON still
        // says dry, the oven's status doesn't.
        state.status.as_mut().unwrap().temperature_bulbs_mode = "wet".into();
        let wet = steam(&state, 80.0).unwrap();
        assert_eq!(wet["mode"], "relative-humidity");
        assert_eq!(wet["relativeHumidity"]["setpoint"], 80.0);
        assert!(matches!(steam(&state, 0.0), Err(SmError::Conflict(_))));
    }

    #[test]
    fn steam_off_is_refused_in_a_wet_preheat() {
        let state = with_steam_on(cooking_on(&["preheat", "cook"], 0));
        let stages = stage_update(
            &state,
            ControlRequest::Mode {
                mode: "wet".into(),
                celsius: Some(60.0),
            },
        );
        let mut wet = cooking_on(&["preheat", "cook"], 0);
        wet.oven_cook.as_mut().unwrap().raw_stages = stages;
        assert!(matches!(
            main_control(&wet, &ControlRequest::Steam { pct: 0.0 }),
            Err(SmError::Conflict(_))
        ));
    }

    #[test]
    fn the_wet_bulb_is_refused_with_the_steam_off() {
        let wet = ControlRequest::Mode {
            mode: "wet".into(),
            celsius: Some(65.0),
        };
        // Mid-cook, from the oven's status.
        let state = cooking_on(&["cook"], 0);
        assert!(matches!(
            main_control(&state, &wet),
            Err(SmError::Conflict(_))
        ));
        assert!(main_control(&with_steam_on(state), &wet).is_ok());

        // In a preheat, from the stages: the stage after has no steam.
        let mut state = cooking_on(&["preheat", "cook"], 0);
        let raw = &mut state.oven_cook.as_mut().unwrap().raw_stages;
        raw[0] = stages::with_steam(&raw[0], 30.0);
        assert!(matches!(
            main_control(&state, &wet),
            Err(SmError::Conflict(_))
        ));

        // Dry needs no steam.
        let dry = ControlRequest::Mode {
            mode: "dry".into(),
            celsius: Some(180.0),
        };
        assert!(main_control(&cooking_on(&["cook"], 0), &dry).is_ok());
    }

    /// A local-mode state preheating to 32 °C, with a 2 °F tolerance, before
    /// a cook stage that waits for the user or not.
    fn preheating(next_waits: bool) -> SmState {
        let mut preheat = stage(Some("c-preheat"), "preheat", false, None);
        preheat.temperature_c = 32.0;
        let mut state = local_state();
        state.preheat_tolerance_c = 2.0 / 1.8;
        state.oven_cook = Some(OvenCook {
            cook_id: "c".into(),
            stages: vec![preheat, stage(Some("c"), "cook", next_waits, Some(600))],
            raw_stages: Vec::new(),
            seconds_elapsed: 0,
        });
        state
    }

    fn preheat_report(celsius: f32) -> OvenStatus {
        let mut status = oven_status("cook", 0);
        status.active_stage_index = Some(0);
        status.temperature_c = celsius;
        status
    }

    fn started_stage(effects: &[SmEffect]) -> Option<&str> {
        match effect_ws(effects) {
            Some(WsCommand::Control {
                control: OvenControl::StartStage { stage_id },
                ..
            }) => Some(stage_id),
            _ => None,
        }
    }

    #[test]
    fn a_preheat_stalled_within_tolerance_starts_the_next_stage() {
        let mut state = preheating(false);
        let t0 = Instant::now();
        let mut at = |secs, celsius| {
            let mut status = preheat_report(celsius);
            settle_preheat(&mut state, &mut status, t0 + Duration::from_secs(secs))
        };
        assert!(at(0, 31.0).is_empty());
        assert!(at(5, 31.2).is_empty());
        assert_eq!(started_stage(&at(10, 31.1)), Some("c"));
        // Once only.
        assert!(at(15, 31.1).is_empty());
    }

    #[test]
    fn a_preheat_still_short_of_the_tolerance_is_left_alone() {
        let mut state = preheating(false);
        let t0 = Instant::now();
        let mut at = |secs, celsius| {
            let mut status = preheat_report(celsius);
            settle_preheat(&mut state, &mut status, t0 + Duration::from_secs(secs))
        };
        assert!(at(0, 31.0).is_empty());
        // Dropping out of the band restarts the window.
        assert!(at(5, 30.5).is_empty());
        assert!(at(10, 31.0).is_empty());
        assert!(at(15, 31.0).is_empty());
        assert_eq!(started_stage(&at(20, 31.0)), Some("c"));
    }

    #[test]
    fn a_settled_preheat_before_a_waiting_stage_shows_as_waiting() {
        let mut state = preheating(true);
        let t0 = Instant::now();
        let mut at = |secs, celsius| {
            let mut status = preheat_report(celsius);
            let effects = settle_preheat(&mut state, &mut status, t0 + Duration::from_secs(secs));
            assert!(effects.is_empty(), "the user starts a waiting stage");
            status.stage_transition_pending_user_action
        };
        assert!(!at(0, 31.0));
        assert!(at(10, 31.0));
        // For as long as the oven stays on the preheat, even if it dips.
        assert!(at(15, 29.0));
    }

    #[test]
    fn preheats_are_left_to_the_oven_in_cloud_mode() {
        let mut state = preheating(false);
        state.local = false;
        let t0 = Instant::now();
        for secs in [0, 10, 20] {
            let mut status = preheat_report(31.5);
            assert!(
                settle_preheat(&mut state, &mut status, t0 + Duration::from_secs(secs)).is_empty()
            );
        }
    }

    /// A local-mode state cooking the last stage of a timed cook that turns
    /// the oven off at the end or not, with the lamp on.
    fn last_stage(turn_off: bool, probe: bool) -> SmState {
        let mut last = stage(Some("ios-s2"), "cook", false, (!probe).then_some(600));
        if probe {
            last.probe_added = Some(true);
            last.probe_target_c = Some(60.0);
        }
        let stages = vec![stage(Some("ios-s1"), "cook", false, Some(600)), last];
        let mut current = cook(stages.clone());
        current.stages[1].turn_off_at_end = turn_off.then_some(true);
        let mut state = local_state();
        state.oven_cook = Some(OvenCook {
            cook_id: "ios-c".into(),
            stages,
            raw_stages: Vec::new(),
            seconds_elapsed: 0,
        });
        let _ = apply_apo_state(&mut state, on_last_stage(|_| {}));
        state.current_cook = Some(current);
        state
    }

    fn on_last_stage(edit: impl FnOnce(&mut OvenStatus)) -> OvenStatus {
        let mut status = oven_status("cook", 600);
        status.active_stage_index = Some(1);
        status.lamp_on = true;
        edit(&mut status);
        status
    }

    fn ws_cmds(effects: &[SmEffect]) -> Vec<String> {
        effects
            .iter()
            .filter_map(|e| match e {
                SmEffect::Ws(WsCommand::SendStop { .. }) => Some("stop".to_string()),
                SmEffect::Ws(WsCommand::Control { control, .. }) => Some(format!("{control:?}")),
                SmEffect::Ws(WsCommand::SendStart { .. }) => Some("start".to_string()),
                _ => None,
            })
            .collect()
    }

    fn done(status: &mut OvenStatus) {
        status.cook_done = true;
        status.timer_mode = "idle".into();
    }

    #[test]
    fn a_cook_set_to_turn_off_is_stopped_when_done_with_the_lamp_first() {
        let mut state = last_stage(true, false);
        assert!(ws_cmds(&apply_apo_state(&mut state, on_last_stage(|_| {}))).is_empty());

        let effects = apply_apo_state(&mut state, on_last_stage(done));
        assert_eq!(ws_cmds(&effects), ["SetLamp { on: false }", "stop"]);
        assert_eq!(state.lifecycle, Lifecycle::StopPending);

        // Once only, even if the stop is refused.
        let Some(request_id) = state.pending.stop.as_ref().map(|p| p.request_id.clone()) else {
            panic!("expected a pending stop");
        };
        let _ = apply_command_ack(&mut state, &request_id, "error");
        assert!(ws_cmds(&apply_apo_state(&mut state, on_last_stage(done))).is_empty());
    }

    #[test]
    fn a_probe_cook_set_to_turn_off_is_stopped_at_its_target() {
        let mut state = last_stage(true, true);
        let probe = |c| move |s: &mut OvenStatus| s.probe_temperature_c = Some(c);
        assert!(ws_cmds(&apply_apo_state(&mut state, on_last_stage(probe(59.0)))).is_empty());
        assert_eq!(
            ws_cmds(&apply_apo_state(&mut state, on_last_stage(probe(60.0)))),
            ["SetLamp { on: false }", "stop"]
        );
    }

    #[test]
    fn a_done_cook_keeps_holding_unless_set_to_turn_off() {
        let mut state = last_stage(false, false);
        assert!(ws_cmds(&apply_apo_state(&mut state, on_last_stage(done))).is_empty());

        let mut cloud = last_stage(true, false);
        cloud.local = false;
        assert!(ws_cmds(&apply_apo_state(&mut cloud, on_last_stage(done))).is_empty());
    }

    #[test]
    fn the_lamp_comes_on_when_a_cook_starts() {
        let mut state = local_state();
        let _ = apply_apo_state(&mut state, oven_status("idle", 0));
        assert_eq!(
            ws_cmds(&apply_apo_state(&mut state, oven_status("cook", 600))),
            ["SetLamp { on: true }"]
        );

        // Not for a cook already running when the server starts.
        let mut state = local_state();
        assert!(ws_cmds(&apply_apo_state(&mut state, oven_status("cook", 600))).is_empty());
    }

    #[test]
    fn a_start_journals_whether_the_cook_turns_off_at_the_end() {
        let mut state = local_state();
        let _ = apply_apo_state(&mut state, oven_status("idle", 0));
        let mut last = stage(Some("s1"), "cook", false, Some(600));
        last.turn_off_at_end = Some(true);
        state.recipes = vec![recipe(vec![last])];
        let (_, effects) = start_cook(&mut state, "r");
        let extras = effects.iter().find_map(|e| match e {
            SmEffect::Store(StoreCommand::PatchCookRecipeRef { extras, .. }) => Some(extras),
            _ => None,
        });
        assert_eq!(extras.map(|e| e.turn_off_at_end), Some(true));
    }

    #[test]
    fn a_start_keeps_prompts_under_the_ids_the_oven_is_sent() {
        let mut state = local_state();
        let _ = apply_apo_state(&mut state, oven_status("idle", 0));
        let mut waits = stage(Some("android-2"), "cook", true, Some(600));
        waits.prompt = Some("Baste".into());
        state.recipes = vec![recipe(vec![
            stage(Some("1"), "cook", false, Some(60)),
            waits,
        ])];
        let (_, effects) = start_cook(&mut state, "r");
        let Some(WsCommand::SendStart { stages, .. }) = effect_ws(&effects) else {
            panic!("expected a start");
        };
        let ids: Vec<_> = stages.iter().map(|s| s.id.clone().unwrap()).collect();
        assert_eq!(ids, ["ios-1", "ios-2"]);
        let prompts = effects.iter().find_map(|e| match e {
            SmEffect::Store(StoreCommand::PatchCookRecipeRef { extras, .. }) => {
                Some(extras.prompts.clone())
            }
            _ => None,
        });
        assert_eq!(
            prompts,
            Some([("ios-2".to_string(), "Baste".to_string())].into())
        );
    }

    fn fetched_oven_cook_ids(effects: &[SmEffect]) -> Vec<Option<String>> {
        store_cmds(effects)
            .into_iter()
            .filter_map(|c| match c {
                StoreCommand::FetchCurrentCook { oven_cook, .. } => {
                    Some(oven_cook.as_ref().map(|c| c.cook_id.clone()))
                }
                _ => None,
            })
            .collect()
    }

    fn cooking(state: &mut SmState, cook_id: &str) -> Vec<SmEffect> {
        reduce_ws_event(
            state,
            WsEvent::ApoState {
                status: oven_status("cook", 600),
                cook: Some(oven_cook(cook_id)),
            },
        )
    }

    #[test]
    fn idle_to_cooking_fetches_with_the_new_oven_cook() {
        let mut state = local_state();
        let _ = apply_apo_state(&mut state, oven_status("idle", 0));
        state.recipes = vec![recipe(vec![stage(Some("s1"), "cook", false, Some(600))])];
        let _ = start_cook(&mut state, "r");
        let effects = cooking(&mut state, "ios-new");
        assert_eq!(
            fetched_oven_cook_ids(&effects),
            [Some("ios-new".to_string())]
        );
    }

    #[test]
    fn a_start_over_a_running_cook_never_fetches_with_the_old_one() {
        let mut state = local_state();
        let _ = cooking(&mut state, "old");
        state.recipes = vec![recipe(vec![stage(Some("s1"), "cook", false, Some(600))])];
        let (_, effects) = start_cook(&mut state, "r");
        let Some(WsCommand::SendStart { request_id, .. }) = effect_ws(&effects) else {
            panic!("expected a start");
        };
        let request_id = request_id.clone();

        // The periodic refresh while the start is pending.
        let tick = reduce_event(
            &mut state,
            StateMachineEvent::Tick(crate::runtime::types::TickKind::CurrentCookRefresh),
        );
        assert_eq!(fetched_oven_cook_ids(&tick), [None]);

        // The oven reports the new cook, then the ack.
        let _ = cooking(&mut state, "ios-new");
        let effects = apply_command_ack(&mut state, &request_id, "ok");
        assert_eq!(
            fetched_oven_cook_ids(&effects),
            [Some("ios-new".to_string())]
        );
    }

    fn reports(effects: &[SmEffect]) -> Vec<Option<String>> {
        store_cmds(effects)
            .into_iter()
            .filter_map(|c| match c {
                StoreCommand::OvenReported { oven_cook } => {
                    Some(oven_cook.as_ref().map(|c| c.cook_id.clone()))
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn oven_report_goes_to_the_store_before_the_history_refresh() {
        let mut state = SmState::new();
        let _ = cooking(&mut state, "c1");
        let effects = reduce_ws_event(
            &mut state,
            WsEvent::ApoState {
                status: oven_status("idle", 0),
                cook: None,
            },
        );
        let cmds = store_cmds(&effects);
        assert!(matches!(
            cmds.first(),
            Some(StoreCommand::OvenReported { oven_cook: None })
        ));
        assert!(cmds
            .iter()
            .any(|c| matches!(c, StoreCommand::RefreshHistory { .. })));
    }

    #[test]
    fn oven_reports_are_held_back_while_a_start_is_pending() {
        let mut state = local_state();
        let _ = apply_apo_state(&mut state, oven_status("idle", 0));
        state.recipes = vec![recipe(vec![stage(Some("s1"), "cook", false, Some(600))])];
        let _ = start_cook(&mut state, "r");
        // An idle report that crossed the start on its way.
        let idle = reduce_ws_event(
            &mut state,
            WsEvent::ApoState {
                status: oven_status("idle", 0),
                cook: None,
            },
        );
        assert!(reports(&idle).is_empty());
        // Once the oven reports the new cook, reports resume.
        assert_eq!(
            reports(&cooking(&mut state, "ios-new")),
            [Some("ios-new".to_string())]
        );
    }

    #[test]
    fn unsupported_current_cook_keeps_ours() {
        let mut state = SmState::new();
        state.current_cook = Some(cook(vec![stage(Some("s1"), "cook", false, Some(600))]));
        let _ = reduce_store_event(
            &mut state,
            StoreEvent::CurrentCookFetched {
                reason: CurrentCookReason::Periodic,
                result: Err(StoreError::Unsupported),
            },
        );
        assert!(state.current_cook.is_some());
    }

    // External cooking transition (no matching StartPending) uses WsExternal origin.
    #[test]
    fn external_cooking_transition_origin_is_ws_external() {
        let mut state = SmState::new();
        let _ = apply_apo_state(&mut state, oven_status("idle", 0));
        let _ = apply_apo_state(&mut state, oven_status("cook", 1200));
        assert!(matches!(
            state.last_origin,
            Some(TransitionOrigin::WsExternal)
        ));
    }

    // ─── Scheduled starts ────────────────────────────────────────────────

    fn ts(s: &str) -> jiff::Timestamp {
        s.parse().unwrap()
    }

    const AT: &str = "2026-11-07T16:30:00Z";

    /// Local mode, the oven idle and the recipes read, with recipe `r` set
    /// to start at [`AT`].
    fn scheduled_state() -> SmState {
        let mut state = local_state();
        let _ = apply_apo_state(&mut state, oven_status("idle", 0));
        state.recipes = vec![recipe(vec![stage(Some("s1"), "cook", false, Some(600))])];
        state.recipes_loaded = true;
        let (result, _) = schedule_start(
            &mut state,
            ts(AT),
            ScheduledCook::Recipe {
                recipe_id: "r".into(),
            },
            false,
        );
        assert!(result.is_ok());
        state
    }

    fn failure(effects: &[SmEffect]) -> Option<&CommandFailure> {
        effects.iter().find_map(|e| match e {
            SmEffect::CommandFailed(f) => Some(f),
            _ => None,
        })
    }

    fn saved_none(effects: &[SmEffect]) -> bool {
        store_cmds(effects)
            .iter()
            .any(|c| matches!(c, StoreCommand::SaveScheduledStart { scheduled: None }))
    }

    #[test]
    fn scheduling_keeps_it_and_shows_it() {
        let mut state = local_state();
        state.recipes = vec![recipe(vec![stage(Some("s1"), "cook", false, Some(600))])];
        let (result, effects) = schedule_start(
            &mut state,
            ts(AT),
            ScheduledCook::Recipe {
                recipe_id: "r".into(),
            },
            false,
        );
        let shown = result.unwrap().unwrap();
        assert_eq!(shown.at, AT);
        assert_eq!(shown.title, "Recipe");
        assert_eq!(shown.recipe_id.as_deref(), Some("r"));
        assert!(matches!(
            store_cmds(&effects)[..],
            [StoreCommand::SaveScheduledStart { scheduled: Some(_) }]
        ));
        assert!(effects
            .iter()
            .any(|e| matches!(e, SmEffect::PublishReadModel)));
        assert_eq!(state.to_read_model().scheduled_start, Some(shown));
        // Nothing goes to the oven, which needn't be connected yet.
        assert!(effect_ws(&effects).is_none());
    }

    #[test]
    fn scheduling_refuses_an_unknown_recipe_cloud_mode_and_a_second_cook() {
        let mut state = SmState::new();
        let cook = || ScheduledCook::Recipe {
            recipe_id: "r".into(),
        };
        let (result, _) = schedule_start(&mut state, ts(AT), cook(), false);
        assert!(matches!(result, Err(SmError::Unsupported(_))));

        let mut state = local_state();
        let (result, _) = schedule_start(&mut state, ts(AT), cook(), false);
        assert!(matches!(result, Err(SmError::RecipeNotFound(_))));

        let mut state = scheduled_state();
        let later = ts("2026-11-07T18:00:00Z");
        let (result, _) = schedule_start(&mut state, later, cook(), false);
        assert!(matches!(result, Err(SmError::Conflict(_))));
        assert_eq!(state.scheduled.as_ref().unwrap().at, ts(AT));
        let (result, _) = schedule_start(&mut state, later, cook(), true);
        assert!(result.is_ok());
        assert_eq!(state.scheduled.as_ref().unwrap().at, later);
    }

    #[test]
    fn a_scheduled_cook_waits_for_its_time_then_starts() {
        let mut state = scheduled_state();
        assert!(run_scheduled_start(&mut state, ts("2026-11-07T16:29:59Z")).is_empty());
        assert!(state.scheduled.is_some());

        let effects = run_scheduled_start(&mut state, ts("2026-11-07T16:30:03Z"));
        assert!(matches!(
            effect_ws(&effects),
            Some(WsCommand::SendStart { recipe_id, .. }) if recipe_id == "r"
        ));
        assert!(saved_none(&effects));
        assert!(failure(&effects).is_none());
        assert!(state.scheduled.is_none());
        assert_eq!(state.lifecycle, Lifecycle::StartPending);
    }

    #[test]
    fn a_scheduled_manual_cook_starts_its_own_stages() {
        let mut state = local_state();
        let _ = apply_apo_state(&mut state, oven_status("idle", 0));
        let stages = vec![stage(Some("m1"), "cook", false, Some(300))];
        let cook = ScheduledCook::Manual {
            title: "Toast".into(),
            stages,
        };
        let (result, _) = schedule_start(&mut state, ts(AT), cook, false);
        assert_eq!(result.unwrap().unwrap().title, "Toast");
        let effects = run_scheduled_start(&mut state, ts(AT));
        assert!(matches!(
            effect_ws(&effects),
            Some(WsCommand::SendStart { stages, .. }) if stages.len() == 1
        ));
        assert_eq!(state.current_cook.as_ref().unwrap().recipe_title, "Toast");
    }

    #[test]
    fn a_scheduled_cook_never_replaces_a_running_one() {
        let mut state = scheduled_state();
        let _ = apply_apo_state(&mut state, oven_status("cook", 600));
        let effects = run_scheduled_start(&mut state, ts(AT));
        assert!(effect_ws(&effects).is_none());
        let failed = failure(&effects).expect("a command_failed");
        assert_eq!(failed.command, "scheduled_start");
        assert!(
            failed.reason.contains("already cooking"),
            "{}",
            failed.reason
        );
        assert!(saved_none(&effects));
        assert!(state.scheduled.is_none());
    }

    #[test]
    fn a_start_never_ends_a_descale() {
        let mut state = local_state();
        let _ = apply_apo_state(&mut state, oven_status("descale", 0));
        state.recipes = vec![recipe(vec![stage(Some("s1"), "cook", false, Some(600))])];
        let (result, effects) = start_cook(&mut state, "r");
        assert!(matches!(result, Err(SmError::Conflict(ref e)) if e.contains("descaling")));
        assert!(effects.is_empty());
        assert_eq!(state.lifecycle, Lifecycle::Idle);
        let stages = vec![stage(Some("m1"), "cook", false, Some(300))];
        let (result, effects) = start_manual_cook(&mut state, "Toast".into(), stages);
        assert!(result.is_err());
        assert!(effects.is_empty());
    }

    #[test]
    fn a_scheduled_cook_never_ends_a_descale() {
        let mut state = scheduled_state();
        let _ = apply_apo_state(&mut state, oven_status("descale", 0));
        assert_eq!(state.lifecycle, Lifecycle::Idle);
        let effects = run_scheduled_start(&mut state, ts(AT));
        assert!(effect_ws(&effects).is_none());
        let failed = failure(&effects).expect("a command_failed");
        assert!(failed.reason.contains("descaling"), "{}", failed.reason);
        assert!(state.scheduled.is_none());
    }

    #[test]
    fn no_cook_is_scheduled_during_a_descale() {
        let mut state = local_state();
        let _ = apply_apo_state(&mut state, oven_status("descale", 0));
        state.recipes = vec![recipe(vec![stage(Some("s1"), "cook", false, Some(600))])];
        let cook = ScheduledCook::Recipe {
            recipe_id: "r".into(),
        };
        let (result, effects) = schedule_start(&mut state, ts(AT), cook, false);
        assert!(matches!(result, Err(SmError::Conflict(ref e)) if e.contains("descaling")));
        assert!(effects.is_empty());
        assert!(state.scheduled.is_none());
    }

    /// Send a descale to an idle oven, returning its request ID.
    fn send_descale(state: &mut SmState) -> String {
        let outcome = reduce_command(
            state,
            StateMachineCommand::Control {
                request: ControlRequest::Descale,
                reply: oneshot::channel().0,
            },
        );
        let effects = outcome.deliver();
        let Some(WsCommand::Control { request_id, .. }) = effect_ws(&effects) else {
            panic!("expected a control");
        };
        request_id.clone()
    }

    #[test]
    fn a_sent_descale_holds_off_starts_until_the_oven_answers() {
        let mut state = local_state();
        let _ = apply_apo_state(&mut state, oven_status("idle", 0));
        state.recipes = vec![recipe(vec![stage(Some("s1"), "cook", false, Some(600))])];
        let request_id = send_descale(&mut state);

        // The oven still says it's idle.
        assert!(matches!(
            main_control(&state, &ControlRequest::Descale),
            Err(SmError::Conflict(m)) if m.contains("already")
        ));
        let mut starting = state.clone();
        let (result, effects) = start_cook(&mut starting, "r");
        assert!(matches!(result, Err(SmError::Conflict(ref e)) if e.contains("descaling")));
        assert!(effects.is_empty());
        let cook = ScheduledCook::Recipe {
            recipe_id: "r".into(),
        };
        let (result, _) = schedule_start(&mut starting, ts(AT), cook, false);
        assert!(matches!(result, Err(SmError::Conflict(_))));

        // A report of the descale hands the guard to the oven's status.
        let mut reported = state.clone();
        let _ = apply_apo_state(&mut reported, oven_status("descale", 0));
        assert!(reported.descale_sent.is_none());
        assert!(reported.descaling());

        // A refused descale, or a lost connection, leaves the oven free.
        let mut refused = state.clone();
        let _ = apply_command_ack(&mut refused, &request_id, "error");
        assert!(!refused.descaling());
        let mut dropped = state.clone();
        let _ = reduce_event(&mut dropped, StateMachineEvent::Ws(WsEvent::Disconnected));
        assert!(!dropped.descaling());
    }

    #[test]
    fn a_sent_descale_lapses_without_an_answer() {
        let mut state = local_state();
        let _ = apply_apo_state(&mut state, oven_status("idle", 0));
        let request_id = send_descale(&mut state);
        assert!(state.descaling());
        state.descale_sent = Some((request_id, Instant::now() - DESCALE_SENT_TIMEOUT));
        assert!(!state.descaling());
    }

    #[test]
    fn a_scheduled_cook_waits_for_the_oven_until_its_grace_runs_out() {
        let mut state = scheduled_state();
        state.connectivity = Connectivity::Disconnected;
        assert!(run_scheduled_start(&mut state, ts("2026-11-07T16:39:00Z")).is_empty());
        assert!(state.scheduled.is_some());

        // Back in time: it starts.
        let mut back = state.clone();
        back.connectivity = Connectivity::Connected {
            cooker_id: Some("oven".into()),
        };
        let effects = run_scheduled_start(&mut back, ts("2026-11-07T16:39:30Z"));
        assert!(effect_ws(&effects).is_some());

        // Not back: dropped, loudly.
        let effects = run_scheduled_start(&mut state, ts("2026-11-07T16:40:01Z"));
        assert!(effect_ws(&effects).is_none());
        assert!(failure(&effects).is_some());
        assert!(state.scheduled.is_none());
    }

    #[test]
    fn a_scheduled_cook_waits_for_the_recipes_to_be_read() {
        let mut state = scheduled_state();
        state.recipes_loaded = false;
        state.recipes.clear();
        assert!(run_scheduled_start(&mut state, ts(AT)).is_empty());
        assert!(state.scheduled.is_some());
    }

    #[test]
    fn a_scheduled_recipe_since_deleted_is_dropped() {
        let mut state = scheduled_state();
        state.recipes.clear();
        let effects = run_scheduled_start(&mut state, ts(AT));
        assert!(effect_ws(&effects).is_none());
        let failed = failure(&effects).expect("a command_failed");
        assert!(
            failed.reason.contains("recipe not found"),
            "{}",
            failed.reason
        );
        assert!(state.scheduled.is_none());
    }

    #[test]
    fn a_scheduled_cook_can_start_now_or_be_cancelled() {
        let mut state = scheduled_state();
        let (result, effects) = match start_scheduled(&mut state) {
            Ok(effects) => (Ok(()), effects),
            Err(e) => (Err(e), Vec::new()),
        };
        assert!(result.is_ok());
        assert!(effect_ws(&effects).is_some());
        assert!(matches!(
            start_scheduled(&mut state),
            Err(Blocked::Fail(SmError::Conflict(_)))
        ));

        let mut state = scheduled_state();
        let (tx, _rx) = oneshot::channel();
        let effects = reduce_command(
            &mut state,
            StateMachineCommand::CancelScheduledStart { reply: tx },
        )
        .deliver();
        assert!(saved_none(&effects));
        assert!(state.scheduled.is_none());
        // Again, with nothing to cancel: fine, and nothing to save.
        let (tx, rx) = oneshot::channel();
        let effects = reduce_command(
            &mut state,
            StateMachineCommand::CancelScheduledStart { reply: tx },
        )
        .deliver();
        assert!(effects.is_empty());
        assert!(matches!(rx.blocking_recv(), Ok(Ok(()))));
    }

    /// `ControlRequest::AtEnd { off }` through `reduce_command`, as HTTP and
    /// MQTT send it: its reply and effects.
    fn at_end(state: &mut SmState, off: bool) -> (Result<(), SmError>, Vec<SmEffect>) {
        let (tx, rx) = oneshot::channel();
        let outcome = reduce_command(
            state,
            StateMachineCommand::Control {
                request: ControlRequest::AtEnd { off },
                reply: tx,
            },
        );
        let effects = outcome.deliver();
        (rx.blocking_recv().unwrap(), effects)
    }

    fn turns_off(state: &SmState) -> Option<Option<bool>> {
        state
            .current_cook
            .as_ref()
            .map(|c| c.stages.last().and_then(|s| s.turn_off_at_end))
    }

    #[test]
    fn at_end_is_refused_in_cloud_mode_and_without_a_cook() {
        let mut state = last_stage(false, false);
        state.local = false;
        assert!(matches!(
            at_end(&mut state, true).0,
            Err(SmError::Unsupported(_))
        ));

        let mut idle = local_state();
        let _ = apply_apo_state(&mut idle, oven_status("idle", 0));
        assert!(matches!(
            at_end(&mut idle, true).0,
            Err(SmError::NotCooking)
        ));
    }

    #[test]
    fn at_end_changes_the_last_stage_journals_it_and_publishes() {
        let mut state = last_stage(false, false);
        // Taken by its own arm, not `control`, which would panic on it.
        let (result, effects) = at_end(&mut state, true);
        assert!(result.is_ok());
        assert_eq!(turns_off(&state), Some(Some(true)));
        assert!(effects.iter().any(|e| matches!(
            e,
            SmEffect::Store(StoreCommand::SetTurnOffAtEnd { cook_id, off: true }) if cook_id == "ios-c"
        )));
        assert!(effects
            .iter()
            .any(|e| matches!(e, SmEffect::PublishReadModel)));

        let _ = at_end(&mut state, false);
        assert_eq!(turns_off(&state), Some(None));
    }

    #[test]
    fn a_refresh_from_before_the_choice_does_not_undo_it() {
        let mut state = last_stage(false, false);
        let stale = state.current_cook.clone();
        let _ = at_end(&mut state, true);
        // A fetch queued before the change is answered from the old journal.
        let _ = reduce_store_event(
            &mut state,
            StoreEvent::CurrentCookFetched {
                reason: CurrentCookReason::StartCommandAccepted,
                result: Ok(stale),
            },
        );
        assert_eq!(turns_off(&state), Some(Some(true)));
        // So the oven is turned off when the timer ends.
        let effects = apply_apo_state(&mut state, on_last_stage(done));
        assert_eq!(ws_cmds(&effects), ["SetLamp { on: false }", "stop"]);
    }

    #[test]
    fn keep_holding_mid_cook_leaves_the_oven_on() {
        let mut state = last_stage(true, false);
        let _ = at_end(&mut state, false);
        assert!(ws_cmds(&apply_apo_state(&mut state, on_last_stage(done))).is_empty());
    }

    #[test]
    fn turning_off_needs_a_last_stage_that_ends_by_itself() {
        // A probe stage can.
        let mut probe = last_stage(false, true);
        assert!(at_end(&mut probe, true).0.is_ok());

        // A stage with neither can't, but can keep holding.
        let mut open = last_stage(false, false);
        if let Some(cook) = open.oven_cook.as_mut() {
            let last = cook.stages.last_mut().unwrap();
            last.duration_secs = None;
            last.timer_added = Some(false);
        }
        assert!(matches!(
            at_end(&mut open, true).0,
            Err(SmError::Conflict(_))
        ));
        assert!(at_end(&mut open, false).0.is_ok());

        // Nor can one with a duration but the timer off, as the oven can
        // send it: the timer never runs out.
        let mut timer_off = last_stage(false, false);
        if let Some(cook) = timer_off.oven_cook.as_mut() {
            let last = cook.stages.last_mut().unwrap();
            last.duration_secs = Some(600);
            last.timer_added = Some(false);
        }
        assert!(matches!(
            at_end(&mut timer_off, true).0,
            Err(SmError::Conflict(_))
        ));

        // Nor can a preheat-only cook.
        let mut preheat = last_stage(false, false);
        if let Some(cook) = preheat.oven_cook.as_mut() {
            cook.stages.truncate(1);
            cook.stages[0].kind = "preheat".into();
            cook.stages[0].duration_secs = None;
            cook.stages[0].timer_added = None;
        }
        assert!(matches!(
            at_end(&mut preheat, true).0,
            Err(SmError::Conflict(_))
        ));
    }

    #[test]
    fn at_end_is_refused_once_the_stop_is_sent() {
        let mut state = last_stage(true, false);
        let _ = apply_apo_state(&mut state, on_last_stage(done));
        assert_eq!(state.lifecycle, Lifecycle::StopPending);
        assert!(matches!(
            at_end(&mut state, false).0,
            Err(SmError::Conflict(_))
        ));
    }

    #[test]
    fn a_choice_the_store_could_not_save_is_reported() {
        let mut state = last_stage(false, false);
        let effects = reduce_store_event(
            &mut state,
            StoreEvent::TurnOffAtEndSaved {
                cook_id: "ios-c".into(),
                result: Err(StoreError::Other("disk full".into())),
            },
        );
        assert_eq!(failures(&effects).len(), 1);
        assert_eq!(failures(&effects)[0].0, "at_end");
    }

    #[test]
    fn status_shows_the_scheduled_cook() {
        let mut state = scheduled_state();
        let (tx, rx) = oneshot::channel();
        let _ = reduce_command(&mut state, StateMachineCommand::GetStatus { reply: tx }).deliver();
        let status = rx.blocking_recv().unwrap().unwrap();
        assert_eq!(status.scheduled_start.unwrap().at, AT);
    }
}
