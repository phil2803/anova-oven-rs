#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use serde::{Deserialize, Serialize};

/// Current state of the oven, as served by `GET /status`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OvenStatus {
    /// Operating mode: `"idle"`, `"cook"`, or `"preheat"`.
    pub mode: String,
    /// Temperature unit preference: `"F"` or `"C"`.
    pub temperature_unit: String,

    /// Current dry-bulb temperature in Celsius.
    pub temperature_c: f32,
    /// Target temperature in Celsius, if a cook is active.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_temperature_c: Option<f32>,
    /// Wet-bulb target in Celsius, if a wet-bulb (sous vide) cook is active.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wet_target_temperature_c: Option<f32>,
    /// Temperature bulb mode: `"dry"` or `"wet"` (sous vide).
    pub temperature_bulbs_mode: String,
    /// Current top dry-bulb temperature in Celsius.
    pub dry_top_temperature_c: f32,
    /// Current bottom dry-bulb temperature in Celsius.
    pub dry_bottom_temperature_c: f32,
    /// Current wet-bulb temperature in Celsius.
    pub wet_bulb_temperature_c: f32,
    /// Current probe temperature in Celsius, if probe is connected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probe_temperature_c: Option<f32>,
    /// Probe target in Celsius, if the current stage cooks to a probe
    /// temperature.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probe_target_temperature_c: Option<f32>,

    /// Seconds left on the timer — the oven's `timer.current` counts *down*
    /// from [`Self::timer_total_secs`] towards zero, and reads as the full
    /// duration both before a stage's timer starts and after it expires.
    /// (The WebSocket field was long documented here as seconds *elapsed*;
    /// it isn't — a display showing `total - current` counts up.)
    pub timer_current_secs: u64,
    /// Timer total duration, in seconds.
    pub timer_total_secs: u64,
    /// Timer mode: `"idle"` or `"running"`.
    pub timer_mode: String,

    /// Current relative humidity percentage (0–100).
    pub steam_pct: f32,
    /// Steam target percentage (0–100), if a cook is active.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steam_target_pct: Option<f32>,
    /// Steam generator mode: `"idle"`, `"steam-percentage"` or
    /// `"relative-humidity"` (the latter two while steaming, by percentage or
    /// to a humidity on the wet bulb).
    pub steam_generator_mode: String,
    /// Boiler temperature in Celsius.
    pub boiler_celsius: f32,
    /// Boiler wattage.
    pub boiler_watts: f32,
    /// Whether the boiler requires descaling.
    pub boiler_descale_required: bool,
    /// Evaporator temperature in Celsius.
    pub evaporator_celsius: f32,
    /// Evaporator wattage.
    pub evaporator_watts: f32,

    /// Fan speed (0–100).
    pub fan_speed: u32,

    /// Whether the top heating element is on.
    pub heating_element_top_on: bool,
    /// Top heating element wattage.
    pub heating_element_top_watts: f32,
    /// Whether the rear heating element is on.
    pub heating_element_rear_on: bool,
    /// Rear heating element wattage.
    pub heating_element_rear_watts: f32,
    /// Whether the bottom heating element is on.
    pub heating_element_bottom_on: bool,
    /// Bottom heating element wattage.
    pub heating_element_bottom_watts: f32,

    /// Whether the lamp is on.
    pub lamp_on: bool,
    /// Lamp preference setting: `"on"` or `"off"`.
    pub lamp_preference: String,

    /// Whether the vent is open.
    pub vent_open: bool,
    /// Whether the door is open.
    pub door_open: bool,
    /// Whether the water tank is empty.
    pub water_tank_empty: bool,
    /// Faults the oven reports, as short names such as `"top_element_failed"`
    /// or `"triacs_failed"`, in a fixed order. Empty while all is well.
    #[serde(default)]
    pub faults: Vec<String>,
    /// The oven couldn't wet the wet bulb's wick, so the wet-bulb reading
    /// (the sous vide temperature) isn't reliable.
    #[serde(default)]
    pub wet_bulb_dose_failed: bool,
    /// The oven's firmware version, from its system info.
    #[serde(default)]
    pub firmware_version: Option<String>,

    /// Zero-based index of the stage the oven currently considers active, as
    /// reported by `state.cook.activeStageIndex`. Authoritative source for
    /// "which stage is the oven on right now"; prefer this over heuristic
    /// inference from mode/timer/target.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_stage_index: Option<usize>,
    /// Stage id the oven currently considers active, as reported by
    /// `state.cook.activeStageId`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_stage_id: Option<String>,

    /// `true` once the last stage's timer has run out. The oven keeps holding
    /// the last stage's settings until someone stops it, as it does under
    /// Anova's cloud. Only reported in local mode, where the server sees the
    /// oven's own state.
    #[serde(default, skip_serializing_if = "core::ops::Not::not")]
    pub cook_done: bool,

    /// The oven's `cookId` for the running cook: the one sent with
    /// `CMD_APO_START`, or the oven's own for a cook started from its panel.
    /// Identifies the cook across restarts and reconnects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cook_id: Option<String>,

    /// The oven's own `stageTransitionPendingUserAction`: a stage is done and
    /// the oven is waiting to be told to go on (`POST /next-stage`). Also set,
    /// with [`cook_done`](Self::cook_done), once the last stage's timer ends.
    /// Only reported in local mode.
    #[serde(default, skip_serializing_if = "core::ops::Not::not")]
    pub stage_transition_pending_user_action: bool,

    /// Server-derived cook progression (present only while cooking).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cook_progress: Option<CookProgress>,

    /// Health of the server's own upstream WebSocket link to Anova at the time
    /// this status was served. `None` from servers predating this field. Lets a
    /// display client (the pico) distinguish a fresh reading from a cached one
    /// the server keeps serving 200s for while its Anova link is down — which
    /// it otherwise cannot, since a stale `/status` is still a 200.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream: Option<UpstreamHealth>,

    /// The cook set to start later, if there is one (local mode). Served
    /// whether or not the oven is cooking, since the oven may be busy when
    /// it's set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled_start: Option<ScheduledStart>,
}

/// A cook set to start later, with "Start in" or "Start at" (local mode).
/// Served by `GET /scheduled` and on [`OvenStatus::scheduled_start`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ScheduledStart {
    /// When it starts, RFC 3339 in UTC (e.g. `2026-11-07T16:30:00Z`).
    pub at: String,
    /// The recipe's title, or the manual cook's.
    pub title: String,
    /// The saved recipe it starts, looked up when it starts. `None` for a
    /// manual cook, whose stages were given when it was set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipe_id: Option<String>,
}

/// Health of the server→Anova WebSocket link, surfaced on `GET /status` so a
/// display client can flag stale data without a second request. The server's
/// `/health` endpoint exposes the same connection state plus more detail.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct UpstreamHealth {
    /// Is the server's WebSocket to Anova currently connected?
    pub connected: bool,
    /// Seconds the link has been continuously disconnected (`0` when
    /// connected). A client warns once this exceeds its grace period, so the
    /// routine ~5s max-connection-age reconnects stay silent.
    pub disconnected_secs: u64,
    /// Seconds the oven itself has been offline (off WiFi, unplugged, or in
    /// local mode not connected to the server); `None` while it is online and
    /// from servers predating this field. When set, `connected` is false
    /// because of the oven, not the server's link to Anova, and this can be
    /// longer than `disconnected_secs`: it counts from when the oven went
    /// offline, not from when the server noticed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oven_offline_secs: Option<u64>,
}

/// Server-derived cook progression, included in `GET /status` while a cook is
/// active.
///
/// Kept separate from [`CurrentCook`] so clients (the pico in particular) can
/// poll `/status` at 1 Hz without re-deserializing static stage configuration
/// each tick.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CookProgress {
    /// Human-readable recipe name (mirrors [`CurrentCook::recipe_title`]).
    pub recipe_title: String,
    /// Zero-based index of the currently-running stage within
    /// [`CurrentCook::stages`].
    pub current_stage_index: usize,
    /// Total number of stages in the cook.
    pub total_stage_count: usize,
    /// Short description of the current stage (title or derived summary).
    pub current_stage_description: String,
    /// Current stage kind: `"preheat"` or `"cook"`.
    pub current_stage_kind: String,
    /// `true` when the current stage is complete and the next stage requires
    /// explicit user action. Clients should show a "start next stage" prompt.
    pub next_stage_ready: bool,
    /// Short description of the next stage (present only when
    /// [`next_stage_ready`] is `true`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_stage_description: Option<String>,
    /// What the next stage tells the user to do before starting it (its
    /// [`Stage::prompt`]). Present only when [`next_stage_ready`] is `true`
    /// and the stage has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_stage_prompt: Option<String>,
    /// Zero-based index of the current stage as the user counts them (see
    /// [`steps`]), which is what anything shown to the user should number.
    #[serde(default)]
    pub current_step_index: usize,
    /// How many stages the cook has as the user counts them (see [`steps`]).
    #[serde(default)]
    pub step_count: usize,
    /// When the current stage started, in Unix seconds, so a client can
    /// count up through a stage with no timer, as the oven's display does.
    /// Unix seconds rather than an ISO string like `CurrentCook::started_at`,
    /// so the pico needn't parse dates. The MQTT state carries both stage
    /// times as ISO strings as well.
    /// The oven's stage, not the step: a preheat's cook stage starts its own
    /// count, as on the oven. `None` when the server didn't see the stage
    /// start (it started, or the oven was away, while the stage began).
    #[serde(default)]
    pub stage_started_at: Option<i64>,
    /// When the current stage's timer runs out, in Unix seconds; `None`
    /// without a running timer. It stays put between the oven's reports, so
    /// a countdown built on it doesn't jump.
    #[serde(default)]
    pub stage_ends_at: Option<i64>,
}

/// A recipe's stages as its user sees them, as ranges of the oven's stages.
/// The oven runs a preheat and the cook stage after it as two stages, but
/// they are one stage in the recipe editor, so they are one step here.
/// Anything shown to the user counts steps, and calls them stages.
pub fn steps(stages: &[Stage]) -> Vec<core::ops::Range<usize>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < stages.len() {
        let paired =
            stages[i].kind == "preheat" && stages.get(i + 1).is_some_and(|s| s.kind != "preheat");
        let end = i + if paired { 2 } else { 1 };
        out.push(i..end);
        i = end;
    }
    out
}

/// The step (see [`steps`]) that the oven's stage `index` belongs to.
pub fn step_of(stages: &[Stage], index: usize) -> Option<usize> {
    steps(stages).iter().position(|r| r.contains(&index))
}

impl OvenStatus {
    /// Current temperature in Celsius, matching what the Anova app displays.
    ///
    /// In dry-bulb mode this is the dry-bulb reading; in wet-bulb (sous vide)
    /// mode this is the wet-bulb reading.
    pub fn current_temperature_c(&self) -> f32 {
        if self.temperature_bulbs_mode == "wet" {
            self.wet_bulb_temperature_c
        } else {
            self.temperature_c
        }
    }

    /// Whether the oven is actively cooking: not idle, and not running its
    /// own descale program.
    pub fn is_cooking(&self) -> bool {
        self.mode != "idle" && !self.is_descaling()
    }

    /// Whether the oven runs its descale program (mode `"descale"`, seen on
    /// firmware 2.1.16). It isn't a cook: it has no stages and no timer in
    /// the state, and it must never be stopped or recorded as one.
    pub fn is_descaling(&self) -> bool {
        self.mode == "descale"
    }

    /// Infer the human-readable phase: "Preheating", "Cooking", or "Idle".
    ///
    /// The WebSocket `state.mode` reports `"cook"` for both preheat and cook
    /// stages. During preheat, the timer is idle and hasn't started counting.
    pub fn phase(&self) -> &'static str {
        match self.mode.as_str() {
            "idle" => "Idle",
            "descale" => "Descaling",
            "cook" if self.timer_mode == "idle" && self.timer_current_secs == 0 => "Preheating",
            "cook" => "Cooking",
            _ => "Unknown",
        }
    }

    /// Infer the stage `kind` value matching the current phase.
    ///
    /// Returns `"preheat"` or `"cook"` to match against [`Stage::kind`].
    pub fn stage_kind(&self) -> &'static str {
        match self.mode.as_str() {
            "cook" if self.timer_mode == "idle" && self.timer_current_secs == 0 => "preheat",
            _ => "cook",
        }
    }

    /// Which of `stages` this status is reporting on, if it can be resolved.
    ///
    /// Two sources, most authoritative first:
    ///
    /// 1. [`Self::cook_progress`], the server's tracked index. That tracker
    ///    already prefers the oven's own `activeStageIndex` and falls back to a
    ///    heuristic of its own, so it is the best answer available.
    /// 2. [`Self::active_stage_index`] raw, for a status read before the
    ///    tracker has caught up (mid-startup, or the first poll of a cook).
    ///
    /// `None` when neither is present, or when the index is out of range for
    /// `stages` — a cook whose stage list has not been fetched yet, say.
    /// Callers should degrade to what they can say without naming a stage
    /// rather than guessing, because guessing is what this replaced: matching
    /// on [`Stage::kind`] silently picks the wrong stage in any cook with two
    /// stages of the same kind.
    pub fn current_stage<'a>(&self, stages: &'a [Stage]) -> Option<&'a Stage> {
        self.cook_progress
            .as_ref()
            .map(|p| p.current_stage_index)
            .or(self.active_stage_index)
            .and_then(|i| stages.get(i))
    }

    /// Seconds left on the timer as of the moment this status was read from
    /// the oven — the same direction the oven's own panel counts. `None` if no
    /// timer is running.
    pub fn timer_remaining_secs(&self) -> Option<u64> {
        self.timer_remaining_secs_after(0)
    }

    /// [`Self::timer_remaining_secs`] as it reads `elapsed_secs` after this
    /// status was fetched.
    ///
    /// The oven's timer does not wait for us to poll it, so a client that only
    /// ever shows the last number it was sent ticks in poll-sized jumps and
    /// stalls outright whenever a poll is late. Extrapolating from the fetch
    /// time instead gives a timer that counts at 1 Hz on its own and is
    /// re-anchored by every poll, so it can't drift.
    ///
    /// Only a *running* timer is extrapolated — a paused or finished one is
    /// whatever the oven last said. The extrapolation is open-ended, on the
    /// assumption that the caller stops showing a status it can no longer
    /// refresh (the Pico firmware takes the screen over with `ServerOffline`
    /// after three failed polls).
    pub fn timer_remaining_secs_after(&self, elapsed_secs: u64) -> Option<u64> {
        if self.timer_mode == "running" && self.timer_total_secs > 0 {
            Some(self.timer_current_secs.saturating_sub(elapsed_secs))
        } else {
            None
        }
    }
}

/// A saved recipe, as served by `GET /recipes`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Recipe {
    /// Firestore document ID.
    pub id: String,
    pub title: String,
    /// Number of cook stages (convenience field for list views).
    pub stage_count: usize,
    pub stages: Vec<Stage>,
    /// Whether the user wrote this recipe or bookmarked someone else's.
    /// Defaults to [`RecipeSource::Own`] so older servers still parse.
    #[serde(default)]
    pub source: RecipeSource,
}

/// A recipe without its stages, as served by `GET /recipes?view=summary`.
///
/// What a client that only lists and starts recipes needs. The Pico reads the
/// list into a fixed 16 KiB buffer, which a full list outgrows at around 15
/// recipes; summaries are ~100 bytes each.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecipeSummary {
    pub id: String,
    pub title: String,
    pub stage_count: usize,
    #[serde(default)]
    pub source: RecipeSource,
}

impl From<&Recipe> for RecipeSummary {
    fn from(recipe: &Recipe) -> Self {
        Self {
            id: recipe.id.clone(),
            title: recipe.title.clone(),
            stage_count: recipe.stage_count,
            source: recipe.source,
        }
    }
}

/// Where a [`Recipe`] in the user's list came from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecipeSource {
    /// A recipe the user created.
    #[default]
    Own,
    /// Someone else's recipe the user bookmarked.
    Bookmarked,
}

/// A single cook stage within a recipe.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Stage {
    /// Firestore stage document ID (e.g. `android-<uuid>`). Used as the
    /// `stageId` in `CMD_APO_START_STAGE`. Optional to tolerate older
    /// fixtures / hand-built stages.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Stage type: `"preheat"` or `"cook"`.
    pub kind: String,
    /// Target temperature in Celsius.
    pub temperature_c: f32,
    /// Temperature bulb mode: `"dry"` or `"wet"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature_bulbs_mode: Option<String>,
    /// Duration in seconds, if a timed stage.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<u64>,
    /// Whether a timer is active for this stage.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timer_added: Option<bool>,
    /// Whether a probe target is set for this stage.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probe_added: Option<bool>,
    /// Probe target temperature in Celsius, if probe-based.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probe_target_c: Option<f32>,
    /// Steam percentage (0–100).
    pub steam_pct: f32,
    /// Fan speed (0–100).
    pub fan_speed: u8,
    /// Whether user must manually advance to this stage.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_action_required: Option<bool>,
    /// Rack position (1–5), counted from bottom.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rack_position: Option<u8>,
    /// Top heating element on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heating_element_top: Option<bool>,
    /// Rear heating element on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heating_element_rear: Option<bool>,
    /// Bottom heating element on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heating_element_bottom: Option<bool>,
    /// Vent open.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vent_open: Option<bool>,
    /// Stage title, if set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Stop the cook once this stage ends on its timer or probe, as pressing
    /// Stop would. Only on the last stage. Not something the oven knows:
    /// the server acts on it, in local mode only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_off_at_end: Option<bool>,
    /// A sentence for the user while the oven waits to start this stage
    /// (`user_action_required`), e.g. "Rotate the pan". Not something the
    /// oven knows: the server keeps it, in local mode only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
}

impl Stage {
    /// Build a websocket-compatible temperature setpoint payload.
    pub fn websocket_setpoint_json(&self) -> serde_json::Value {
        serde_json::json!({
            "celsius": self.temperature_c,
            "fahrenheit": self.temperature_c * 1.8 + 32.0
        })
    }

    /// Build websocket `temperatureBulbs` payload for this stage.
    pub fn websocket_temperature_bulbs_json(&self) -> serde_json::Value {
        let mode = self.temperature_bulbs_mode.as_deref().unwrap_or("dry");
        let setpoint = self.websocket_setpoint_json();

        if mode == "wet" {
            serde_json::json!({
                "mode": "wet",
                "wet": { "setpoint": setpoint }
            })
        } else {
            serde_json::json!({
                "mode": "dry",
                "dry": { "setpoint": setpoint }
            })
        }
    }

    /// Short human-readable description, suitable for a narrow (≤ 16 char
    /// after scrolling) LCD second row. Used when prompting the user to start
    /// the next stage.
    ///
    /// Rules (first match wins):
    /// 1. Non-empty [`title`] → use as-is.
    /// 2. Otherwise build from kind + temperature + steam + probe + duration.
    /// 3. Fall back to `"Next stage"` when nothing useful is available.
    pub fn short_description(&self) -> String {
        if let Some(title) = self.title.as_deref() {
            if !title.is_empty() {
                return title.into();
            }
        }

        let mut parts: alloc::vec::Vec<String> = alloc::vec::Vec::new();
        if self.kind == "preheat" {
            parts.push("Preheat".into());
        }
        if self.temperature_c > 0.0 {
            parts.push(alloc::format!("{:.0}\u{B0}", self.temperature_c));
        }
        if self.steam_pct > 0.0 {
            parts.push(alloc::format!("{:.0}% steam", self.steam_pct));
        }
        if let Some(target) = self.probe_target_c {
            parts.push(alloc::format!("probe {:.0}\u{B0}", target));
        }
        if let Some(secs) = self.duration_secs {
            if secs > 0 {
                let minutes = (secs + 30) / 60;
                parts.push(alloc::format!("{minutes}m"));
            }
        }

        if parts.is_empty() {
            "Next stage".into()
        } else {
            parts.join(" \u{B7} ")
        }
    }

    /// Normalize fan speed for Anova compatibility.
    ///
    /// The Anova requires fan speed to be 100% when:
    /// - Rear heating element is selected, OR
    /// - Steam is set to any percentage > 0
    ///
    /// This method updates the stage in-place to enforce this rule.
    pub fn normalize_fan_speed(&mut self) {
        let has_rear_heat = self.heating_element_rear.unwrap_or(false);
        let has_steam = self.steam_pct > 0.0;

        if has_rear_heat || has_steam {
            self.fan_speed = 100;
        }
    }
}

impl Recipe {
    /// Normalize all stages in the recipe for Anova compatibility.
    ///
    /// Calls [`Stage::normalize_fan_speed`] on each stage to ensure
    /// fan speed is set to 100% when rear heat or steam are present.
    pub fn normalize(&mut self) {
        for stage in &mut self.stages {
            stage.normalize_fan_speed();
        }
    }
}

/// A cook history entry, as served by `GET /history`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryEntry {
    /// Resolved recipe title, or `"[manual]"` if unknown.
    pub recipe_title: String,
    /// ISO 8601 timestamp when the cook ended.
    pub ended_at: String,
    /// Number of cook stages in the completed cook.
    pub stage_count: usize,
}

/// An in-progress cook, as served by `GET /current-cook`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CurrentCook {
    /// Resolved recipe title, or `"[manual]"` if no recipe reference.
    pub recipe_title: String,
    /// Firestore recipe document ID, if this cook came from a recipe.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recipe_id: Option<String>,
    /// ISO 8601 timestamp when the cook was created.
    pub started_at: String,
    /// Cook stages (same format as recipe stages).
    pub stages: Vec<Stage>,
    /// Number of cook stages (excludes preheat).
    pub cook_stage_count: usize,
    /// Total number of stages (including preheat).
    pub total_stage_count: usize,
}

impl CurrentCook {
    /// Display name: recipe title, or "Custom cook" for custom cooks.
    pub fn display_name(&self) -> &str {
        if self.recipe_title == "[manual]" {
            "Manual cook"
        } else {
            &self.recipe_title
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A mid-cook status: 3600s timer with 300 on the clock, every field
    /// populated. Tests mutate what they care about.
    fn cooking_status() -> OvenStatus {
        OvenStatus {
            mode: "cook".into(),
            temperature_unit: "F".into(),
            temperature_c: 200.0,
            target_temperature_c: Some(220.0),
            temperature_bulbs_mode: "dry".into(),
            dry_top_temperature_c: 201.0,
            dry_bottom_temperature_c: 199.0,
            wet_bulb_temperature_c: 180.0,
            probe_temperature_c: Some(65.0),
            probe_target_temperature_c: None,
            wet_target_temperature_c: None,
            timer_current_secs: 300,
            timer_total_secs: 3600,
            timer_mode: "running".into(),
            steam_pct: 50.0,
            steam_target_pct: Some(30.0),
            steam_generator_mode: "steam-percentage".into(),
            boiler_celsius: 90.0,
            boiler_watts: 240.0,
            boiler_descale_required: false,
            faults: Default::default(),
            wet_bulb_dose_failed: false,
            firmware_version: None,
            evaporator_celsius: 85.0,
            evaporator_watts: 80.0,
            fan_speed: 100,
            heating_element_top_on: true,
            heating_element_top_watts: 800.0,
            heating_element_rear_on: true,
            heating_element_rear_watts: 1200.0,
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

    #[test]
    fn a_descale_is_not_a_cook() {
        let mut status = cooking_status();
        status.mode = "descale".into();
        assert!(status.is_descaling());
        assert!(!status.is_cooking());
        assert_eq!(status.phase(), "Descaling");
        status.mode = "idle".into();
        assert!(!status.is_descaling() && !status.is_cooking());
    }

    #[test]
    fn oven_status_round_trip() {
        let status = cooking_status();
        let json = serde_json::to_string(&status).unwrap();
        let parsed: OvenStatus = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.mode, "cook");
        assert_eq!(parsed.temperature_c, 200.0);
        assert_eq!(parsed.target_temperature_c, Some(220.0));
        assert_eq!(parsed.timer_current_secs, 300);
        assert_eq!(parsed.fan_speed, 100);
        assert!(parsed.heating_element_top_on);
        assert!(!parsed.door_open);
    }

    #[test]
    fn timer_extrapolates_from_the_fetch_but_never_past_zero() {
        let mut status = cooking_status();

        // `timer_current_secs` *is* the time left (3600 total, 300 to go, 5
        // minutes into an hour-long cook), one less for each second since the
        // fetch.
        assert_eq!(status.timer_remaining_secs(), Some(300));
        assert_eq!(status.timer_remaining_secs_after(1), Some(299));
        assert_eq!(status.timer_remaining_secs_after(300), Some(0));
        // A stale status parks at zero rather than wrapping around.
        assert_eq!(status.timer_remaining_secs_after(9999), Some(0));

        // Only a running timer is extrapolated: a paused one is not ticking,
        // so the answer is the same however long ago we asked.
        status.timer_mode = "idle".into();
        assert_eq!(status.timer_remaining_secs_after(10), None);
    }

    /// A stage carrying only the fields the resolver's callers read back.
    fn stage(kind: &str, title: &str) -> Stage {
        Stage {
            id: None,
            kind: kind.into(),
            temperature_c: 200.0,
            temperature_bulbs_mode: None,
            duration_secs: None,
            timer_added: None,
            probe_added: None,
            probe_target_c: None,
            steam_pct: 0.0,
            fan_speed: 100,
            user_action_required: None,
            rack_position: None,
            heating_element_top: None,
            heating_element_rear: None,
            heating_element_bottom: None,
            vent_open: None,
            title: Some(title.into()),
            turn_off_at_end: None,
            prompt: None,
        }
    }

    fn progress_at(index: usize) -> CookProgress {
        CookProgress {
            recipe_title: "Roast Chicken".into(),
            current_stage_index: index,
            total_stage_count: 3,
            current_stage_description: "stage".into(),
            current_stage_kind: "cook".into(),
            next_stage_ready: false,
            next_stage_description: None,
            next_stage_prompt: None,
            current_step_index: index,
            step_count: 3,
            stage_started_at: None,
            stage_ends_at: None,
        }
    }

    #[test]
    fn a_preheat_and_its_cook_are_one_step() {
        let stages = [
            stage("preheat", "Preheat"),
            stage("cook", "Hold"),
            stage("cook", "Steam"),
            stage("preheat", "Heat"),
            stage("preheat", "Alone"),
            stage("cook", "Bake"),
        ];
        assert_eq!(steps(&stages), [0..2, 2..3, 3..4, 4..6]);
        let of: Vec<_> = (0..7).map(|i| step_of(&stages, i)).collect();
        assert_eq!(
            of,
            [Some(0), Some(0), Some(1), Some(2), Some(3), Some(3), None]
        );
        // A preheat that ends the recipe is a step of its own.
        assert_eq!(steps(&stages[..5]), [0..2, 2..3, 3..4, 4..5]);
    }

    /// Preheat, then *two* cook stages — the shape the old kind-matching
    /// heuristic got wrong, since both of the last two are `"cook"`.
    fn three_stages() -> Vec<Stage> {
        vec![
            stage("preheat", "Preheat"),
            stage("cook", "Sear"),
            stage("cook", "Rest"),
        ]
    }

    #[test]
    fn current_stage_reads_the_tracked_index() {
        let mut status = cooking_status();
        status.cook_progress = Some(progress_at(2));
        // Kind-matching would have stopped at "Sear", the first `"cook"` stage.
        assert_eq!(
            status.current_stage(&three_stages()).unwrap().title,
            Some("Rest".into())
        );
    }

    #[test]
    fn current_stage_prefers_the_tracker_over_the_ovens_raw_index() {
        let mut status = cooking_status();
        // The tracker has advanced; the oven's own field lags a poll behind.
        status.cook_progress = Some(progress_at(2));
        status.active_stage_index = Some(1);
        assert_eq!(
            status.current_stage(&three_stages()).unwrap().title,
            Some("Rest".into())
        );
    }

    #[test]
    fn current_stage_falls_back_to_the_ovens_raw_index() {
        let mut status = cooking_status();
        // No tracker yet — mid-startup, or the first poll of a cook.
        status.active_stage_index = Some(1);
        assert_eq!(
            status.current_stage(&three_stages()).unwrap().title,
            Some("Sear".into())
        );
    }

    #[test]
    fn current_stage_is_unresolved_when_nothing_reports_an_index() {
        let status = cooking_status();
        // Better than guessing: callers degrade to what they can say without
        // naming a stage.
        assert!(status.current_stage(&three_stages()).is_none());
    }

    #[test]
    fn current_stage_is_unresolved_when_the_index_is_out_of_range() {
        let mut status = cooking_status();
        status.cook_progress = Some(progress_at(7));
        assert!(status.current_stage(&three_stages()).is_none());
        // Notably including a cook whose stages haven't been fetched yet.
        assert!(status.current_stage(&[]).is_none());
    }

    #[test]
    fn recipe_round_trip() {
        let recipe = Recipe {
            id: "abc123".into(),
            title: "Roast Chicken".into(),
            stage_count: 2,
            source: RecipeSource::Bookmarked,
            stages: vec![
                Stage {
                    id: None,
                    kind: "preheat".into(),
                    temperature_c: 220.0,
                    temperature_bulbs_mode: Some("dry".into()),
                    duration_secs: None,
                    timer_added: None,
                    probe_added: None,
                    probe_target_c: None,
                    steam_pct: 0.0,
                    fan_speed: 100,
                    user_action_required: None,
                    rack_position: None,
                    heating_element_top: None,
                    heating_element_rear: None,
                    heating_element_bottom: None,
                    vent_open: None,
                    title: None,
                    turn_off_at_end: None,
                    prompt: None,
                },
                Stage {
                    id: None,
                    kind: "cook".into(),
                    temperature_c: 190.0,
                    temperature_bulbs_mode: Some("dry".into()),
                    duration_secs: Some(3600),
                    timer_added: Some(true),
                    probe_added: None,
                    probe_target_c: None,
                    steam_pct: 30.0,
                    fan_speed: 80,
                    user_action_required: None,
                    rack_position: None,
                    heating_element_top: None,
                    heating_element_rear: None,
                    heating_element_bottom: None,
                    vent_open: None,
                    title: None,
                    turn_off_at_end: None,
                    prompt: None,
                },
            ],
        };
        let json = serde_json::to_string(&recipe).unwrap();
        let parsed: Recipe = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.id, "abc123");
        assert_eq!(parsed.stages.len(), 2);
        assert_eq!(parsed.stages[1].duration_secs, Some(3600));
        assert_eq!(parsed.source, RecipeSource::Bookmarked);
        assert!(json.contains(r#""source":"bookmarked""#));
    }

    #[test]
    fn recipe_without_source_defaults_to_own() {
        let json = r#"{"id":"a","title":"T","stage_count":0,"stages":[]}"#;
        let parsed: Recipe = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.source, RecipeSource::Own);
    }

    #[test]
    fn history_entry_round_trip() {
        let entry = HistoryEntry {
            recipe_title: "Roast Chicken".into(),
            ended_at: "2024-01-01T12:00:00Z".into(),
            stage_count: 2,
        };
        let json = serde_json::to_string(&entry).unwrap();
        let parsed: HistoryEntry = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.recipe_title, "Roast Chicken");
        assert_eq!(parsed.stage_count, 2);
    }

    #[test]
    fn recipe_summary_drops_stages() {
        let recipe = Recipe {
            id: "abc".into(),
            title: "Roast".into(),
            stage_count: 1,
            stages: Vec::new(),
            source: RecipeSource::Bookmarked,
        };
        let json = serde_json::to_string(&RecipeSummary::from(&recipe)).unwrap();
        assert!(!json.contains("stages"), "{json}");
        let parsed: RecipeSummary = serde_json::from_str(&json).unwrap();
        assert_eq!(
            parsed,
            RecipeSummary {
                id: "abc".into(),
                title: "Roast".into(),
                stage_count: 1,
                source: RecipeSource::Bookmarked,
            }
        );
    }
}
