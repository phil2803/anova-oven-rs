//! Recipe stages as the oven expects them in `CMD_APO_START` and
//! `CMD_APO_UPDATE_COOK_STAGES`, and [`stage_from_json`] for the other
//! direction.
//!
//! Only the stage list lives here. The envelope around it differs by side:
//! the app-side API wraps it as `{command, payload: {type, id, payload},
//! requestId}`, the device side as `{id, type, payload}`.

use uuid::Uuid;

pub fn normalize_stage_id_for_ws(id: Option<&str>) -> String {
    match id {
        Some(raw) if raw.starts_with("ios-") => raw.to_string(),
        Some(raw) if raw.starts_with("android-") => {
            format!("ios-{}", raw.trim_start_matches("android-"))
        }
        Some(raw) if !raw.is_empty() => format!("ios-{raw}"),
        _ => format!("ios-{}", Uuid::new_v4()),
    }
}

fn temperature_bulbs_json(stage: &anova_oven_api::Stage) -> serde_json::Value {
    let temperature_bulbs_mode = stage.temperature_bulbs_mode.as_deref().unwrap_or("dry");
    let setpoint = serde_json::json!({
        "fahrenheit": (stage.temperature_c * 1.8 + 32.0).round() as i32,
        "celsius": stage.temperature_c.round() as i32,
    });

    if temperature_bulbs_mode == "wet" {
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

fn heating_elements_json(stage: &anova_oven_api::Stage) -> serde_json::Value {
    serde_json::json!({
        "top": { "on": stage.heating_element_top.unwrap_or(true) },
        "rear": { "on": stage.heating_element_rear.unwrap_or(true) },
        "bottom": { "on": stage.heating_element_bottom.unwrap_or(true) }
    })
}

/// A `{celsius, fahrenheit}` setpoint in Celsius. The oven keeps whole
/// degrees of each, so a setpoint made in Fahrenheit (400 °F) comes back as
/// 204 °C, which reads as 399 °F. When the Fahrenheit value agrees with the
/// Celsius one to within a degree, it's the more precise of the two.
fn setpoint_celsius(setpoint: &serde_json::Value) -> Option<f64> {
    let celsius = setpoint.get("celsius")?.as_f64()?;
    let from_f = setpoint
        .get("fahrenheit")
        .and_then(|f| f.as_f64())
        .map(|f| ((f - 32.0) / 1.8 * 10.0).round() / 10.0)
        .filter(|c| (c - celsius).abs() <= 1.0);
    Some(from_f.unwrap_or(celsius))
}

/// Parse one stage, as stored in a Firestore recipe or cook and as the oven
/// reports it in `cook.stages`, into [`anova_oven_api::Stage`]. Missing
/// fields fall back to defaults.
pub fn stage_from_json(s: &serde_json::Value) -> anova_oven_api::Stage {
    let id = s
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|t| !t.is_empty())
        .map(String::from);

    let kind = s
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("cook")
        .to_string();

    let temperature_bulbs_mode = s
        .get("temperatureBulbs")
        .and_then(|tb| tb.get("mode"))
        .and_then(|v| v.as_str())
        .map(String::from);

    let temperature_c = s
        .get("temperatureBulbs")
        .and_then(|tb| {
            let mode = tb.get("mode")?.as_str()?;
            setpoint_celsius(tb.get(mode)?.get("setpoint")?)
        })
        .unwrap_or(0.0) as f32;

    let duration_secs = s
        .get("timer")
        .and_then(|t| t.get("initial"))
        .and_then(|t| t.as_u64());

    let timer_added = s.get("timerAdded").and_then(|v| v.as_bool());

    let probe_added = s.get("probeAdded").and_then(|v| v.as_bool());

    let probe_target_c = s
        .get("temperatureProbe")
        .and_then(|tp| tp.get("setpoint"))
        .and_then(setpoint_celsius)
        .map(|v| v as f32);

    let steam_pct = s
        .get("steamGenerators")
        .and_then(|sg| {
            let mode = sg.get("mode")?.as_str()?;
            match mode {
                "steam-percentage" => sg.get("steamPercentage")?.get("setpoint")?.as_f64(),
                "relative-humidity" => sg.get("relativeHumidity")?.get("setpoint")?.as_f64(),
                _ => None,
            }
        })
        .unwrap_or(0.0) as f32;

    let fan_speed = s
        .get("fan")
        .and_then(|f| f.get("speed"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u8;

    let user_action_required = s.get("userActionRequired").and_then(|v| v.as_bool());

    let rack_position = s
        .get("rackPosition")
        .and_then(|v| v.as_u64())
        .map(|v| v as u8);

    let heating_element_top = s
        .get("heatingElements")
        .and_then(|he| he.get("top"))
        .and_then(|t| t.get("on"))
        .and_then(|v| v.as_bool());

    let heating_element_rear = s
        .get("heatingElements")
        .and_then(|he| he.get("rear"))
        .and_then(|r| r.get("on"))
        .and_then(|v| v.as_bool());

    let heating_element_bottom = s
        .get("heatingElements")
        .and_then(|he| he.get("bottom"))
        .and_then(|b| b.get("on"))
        .and_then(|v| v.as_bool());

    let vent_open = s
        .get("vent")
        .and_then(|v| v.get("open"))
        .and_then(|v| v.as_bool());

    let title = s
        .get("title")
        .and_then(|v| v.as_str())
        .filter(|t| !t.is_empty())
        .map(String::from);

    anova_oven_api::Stage {
        id,
        kind,
        temperature_c,
        temperature_bulbs_mode,
        duration_secs,
        timer_added,
        probe_added,
        probe_target_c,
        steam_pct,
        fan_speed,
        user_action_required,
        rack_position,
        heating_element_top,
        heating_element_rear,
        heating_element_bottom,
        vent_open,
        title,
        turn_off_at_end: None,
        prompt: None,
    }
}

/// A `{celsius, fahrenheit}` setpoint, rounded to whole degrees as recipes
/// carry them.
pub fn setpoint_json(celsius: f32) -> serde_json::Value {
    serde_json::json!({
        "celsius": celsius.round() as i32,
        "fahrenheit": (celsius * 1.8 + 32.0).round() as i32,
    })
}

/// `CMD_APO_SET_TEMPERATURE_BULBS`'s payload: the setpoint for `mode`
/// (`dry` or `wet`).
pub fn temperature_bulbs_payload(mode: &str, celsius: f32) -> serde_json::Value {
    let mut payload = serde_json::json!({ "mode": mode });
    payload[mode] = serde_json::json!({ "setpoint": setpoint_json(celsius) });
    payload
}

/// A stage from the oven's `cook.stages`, ready to go back in
/// `CMD_APO_UPDATE_COOK_STAGES`. The oven keeps everything it needs except
/// `stepType` and `stageTransitionType`, which the update that was tested
/// through the probe carried, so those are added back. The `id` is kept as
/// the oven has it: the active stage is matched by it.
pub fn for_update(raw: &serde_json::Value) -> serde_json::Value {
    let mut stage = raw.clone();
    if stage.get("stepType").is_none() {
        stage["stepType"] = "stage".into();
    }
    if stage.get("stageTransitionType").is_none() {
        stage["stageTransitionType"] = "automatic".into();
    }
    stage
}

/// An oven stage with its setpoint changed, in whichever bulb mode it uses.
pub fn with_temperature(raw: &serde_json::Value, celsius: f32) -> serde_json::Value {
    let mut stage = raw.clone();
    let mode = stage["temperatureBulbs"]["mode"]
        .as_str()
        .unwrap_or("dry")
        .to_string();
    stage["temperatureBulbs"]["mode"] = mode.clone().into();
    stage["temperatureBulbs"][mode.as_str()]["setpoint"] = setpoint_json(celsius);
    stage
}

/// `CMD_APO_SET_HEATING_ELEMENTS`'s payload, the same shape as a stage's
/// `heatingElements`.
pub fn heating_elements_payload(top: bool, rear: bool, bottom: bool) -> serde_json::Value {
    serde_json::json!({
        "top": { "on": top },
        "rear": { "on": rear },
        "bottom": { "on": bottom }
    })
}

/// The setpoints a cook takes, in °C.
pub const TEMPERATURE_RANGE_C: std::ops::RangeInclusive<f32> = 25.0..=250.0;
/// The setpoints a wet-bulb (sous vide) cook takes, in °C.
pub const WET_BULB_RANGE_C: std::ops::RangeInclusive<f32> = 25.0..=100.0;

/// The setpoint range for bulb `mode` (`"wet"` or `"dry"`).
pub fn bulb_range_c(mode: &str) -> std::ops::RangeInclusive<f32> {
    if mode == "wet" {
        WET_BULB_RANGE_C
    } else {
        TEMPERATURE_RANGE_C
    }
}

/// Whether an oven stage cooks on the wet bulb.
pub fn is_wet_bulb(raw: &serde_json::Value) -> bool {
    raw["temperatureBulbs"]["mode"].as_str() == Some("wet")
}

/// An oven stage's setpoint, in the bulb mode it uses.
pub fn stage_setpoint_c(raw: &serde_json::Value) -> Option<f32> {
    let bulbs = &raw["temperatureBulbs"];
    let mode = bulbs["mode"].as_str().unwrap_or("dry");
    setpoint_celsius(&bulbs[mode]["setpoint"]).map(|c| c as f32)
}

/// `steamGenerators` for `pct` in a `bulbs_mode` (`"wet"`/`"dry"`) cook:
/// relative humidity on the wet bulb, else steam percentage. `None` = no
/// steam, which a stage shows by leaving `steamGenerators` out.
pub fn steam_generators_json(bulbs_mode: &str, pct: f32) -> Option<serde_json::Value> {
    if pct <= 0.0 {
        return None;
    }
    Some(if bulbs_mode == "wet" {
        serde_json::json!({ "mode": "relative-humidity", "relativeHumidity": { "setpoint": pct } })
    } else {
        serde_json::json!({ "mode": "steam-percentage", "steamPercentage": { "setpoint": pct } })
    })
}

/// `CMD_APO_SET_STEAM_GENERATORS`'s payload. Steam off = mode `idle`.
pub fn steam_generators_payload(bulbs_mode: &str, pct: f32) -> serde_json::Value {
    steam_generators_json(bulbs_mode, pct).unwrap_or_else(|| serde_json::json!({ "mode": "idle" }))
}

/// A stage's steam setpoint, whichever steam mode it is in (0 = none).
pub fn stage_steam_pct(raw: &serde_json::Value) -> f32 {
    let sg = &raw["steamGenerators"];
    let key = match sg["mode"].as_str() {
        Some("steam-percentage") => "steamPercentage",
        Some("relative-humidity") => "relativeHumidity",
        _ => return 0.0,
    };
    sg[key]["setpoint"].as_f64().unwrap_or(0.0) as f32
}

/// The relative humidity a stage switched to the wet bulb gets: what sous
/// vide cooks at.
pub const WET_BULB_HUMIDITY_PCT: f32 = 100.0;

/// An oven stage switched to `mode` bulb at `celsius`. Its steam moves to
/// the new mode's steam mode. Steam percentage and relative humidity aren't
/// the same scale, so dry → wet takes [`WET_BULB_HUMIDITY_PCT`], not the
/// old number; wet → dry keeps the number as a steam percentage.
pub fn with_bulbs_mode(raw: &serde_json::Value, mode: &str, celsius: f32) -> serde_json::Value {
    let mut stage = raw.clone();
    stage["temperatureBulbs"]["mode"] = mode.into();
    stage["temperatureBulbs"][mode]["setpoint"] = setpoint_json(celsius);
    let pct = match stage_steam_pct(raw) {
        p if p > 0.0 && mode == "wet" && !is_wet_bulb(raw) => WET_BULB_HUMIDITY_PCT,
        p => p,
    };
    if let Some(sg) = steam_generators_json(mode, pct) {
        stage["steamGenerators"] = sg;
    }
    stage
}

/// An oven stage with its heating elements changed.
pub fn with_elements(
    raw: &serde_json::Value,
    top: bool,
    rear: bool,
    bottom: bool,
) -> serde_json::Value {
    let mut stage = raw.clone();
    stage["heatingElements"] = heating_elements_payload(top, rear, bottom);
    stage
}

/// An oven stage with its steam changed (removed at 0 %).
pub fn with_steam(raw: &serde_json::Value, pct: f32) -> serde_json::Value {
    let mut stage = raw.clone();
    let bulbs_mode = if is_wet_bulb(raw) { "wet" } else { "dry" };
    match steam_generators_json(bulbs_mode, pct) {
        Some(sg) => stage["steamGenerators"] = sg,
        None => {
            if let Some(o) = stage.as_object_mut() {
                o.remove("steamGenerators");
            }
        }
    }
    stage
}

/// An oven stage with its timer set to `secs`.
pub fn with_timer(raw: &serde_json::Value, secs: u64) -> serde_json::Value {
    let mut stage = raw.clone();
    stage["timer"] = serde_json::json!({ "initial": secs });
    stage
}

/// The `stages` list of a `CMD_APO_START` payload.
pub fn start_stages_json(stages: &[anova_oven_api::Stage]) -> Vec<serde_json::Value> {
    stages
        .iter()
        .map(|stage| {
            let stage_id = normalize_stage_id_for_ws(stage.id.as_deref());

            // All stages start as "automatic"; the iOS app flips the
            // newly-active stage to "manual" via a follow-up
            // CMD_APO_UPDATE_COOK_STAGES after CMD_APO_START_STAGE. Marking a
            // stage as "manual" upfront makes the oven jump to that stage
            // immediately on start, after which CMD_APO_START_STAGE returns
            // "unauthorized".
            let mut stage_obj = serde_json::json!({
                "stepType": "stage",
                "id": stage_id,
                "title": stage.title.as_deref().unwrap_or(""),
                "description": "",
                "type": stage.kind.as_str(),
                "userActionRequired": stage.user_action_required.unwrap_or(false),
                "stageTransitionType": "automatic",
                "temperatureBulbs": temperature_bulbs_json(stage),
                "heatingElements": heating_elements_json(stage),
                "fan": { "speed": stage.fan_speed },
                "vent": { "open": stage.vent_open.unwrap_or(false) },
                "rackPosition": stage.rack_position.unwrap_or(3),
            });

            // Only emit `steamGenerators` when the stage actually uses steam.
            // The iOS app omits it for 0%-steam stages; including it forces a
            // steam-mode reconfiguration that the oven does not expect on e.g.
            // a dry preheat. A wet-bulb (sous vide) stage steams to a relative
            // humidity, as a cook switched to wet bulb mid-cook does, not by
            // steam percentage.
            let bulbs_mode = stage.temperature_bulbs_mode.as_deref().unwrap_or("dry");
            if let Some(sg) = steam_generators_json(bulbs_mode, stage.steam_pct) {
                stage_obj["steamGenerators"] = sg;
            }

            if let Some(duration) = stage.duration_secs {
                stage_obj["timerAdded"] = serde_json::json!(true);
                stage_obj["probeAdded"] = serde_json::json!(false);
                stage_obj["timerStartOnDetect"] = serde_json::json!(false);
                stage_obj["timer"] = serde_json::json!({ "initial": duration });
            } else if let Some(probe_target_c) = stage.probe_target_c {
                stage_obj["timerAdded"] = serde_json::json!(false);
                stage_obj["probeAdded"] = serde_json::json!(true);
                stage_obj["temperatureProbe"] = serde_json::json!({
                    "setpoint": {
                        "fahrenheit": (probe_target_c * 1.8 + 32.0).round() as i32,
                        "celsius": probe_target_c.round() as i32,
                    }
                });
            }
            // Preheat (and other stages without timer/probe) omit both
            // `timerAdded` and `probeAdded` entirely — iOS does the same.

            stage_obj
        })
        .collect()
}

/// Restore the `timer_added`/`probe_added` flags of a stage the oven
/// reported. It echoes back the `timer` or `temperatureProbe` it was sent but
/// not the flags, so they're read back the way [`start_stages_json`] chose
/// them: a timer if there's a duration, else a probe if there's a target.
/// Flags already present, and preheat stages (which end at temperature),
/// are left alone.
pub fn restore_end_flags(stage: &mut anova_oven_api::Stage) {
    if stage.kind == "preheat" || stage.timer_added.is_some() || stage.probe_added.is_some() {
        return;
    }
    let timer = stage.duration_secs.is_some_and(|d| d > 0);
    let probe = !timer && stage.probe_target_c.is_some();
    stage.timer_added = Some(timer);
    stage.probe_added = Some(probe);
}

/// The `stages` list of a `CMD_APO_UPDATE_COOK_STAGES` payload. The stage
/// whose ID matches `active_stage_id` is marked `manual`.
#[cfg_attr(not(test), allow(dead_code))] // Used once stage advance lands (Phase 4).
pub fn update_cook_stages_json(
    stages: &[anova_oven_api::Stage],
    active_stage_id: &str,
) -> Vec<serde_json::Value> {
    stages
        .iter()
        .map(|stage| {
            let stage_id = normalize_stage_id_for_ws(stage.id.as_deref());
            let transition_type = if stage_id == active_stage_id {
                "manual"
            } else {
                "automatic"
            };

            let mut stage_obj = serde_json::json!({
                "stepType": "stage",
                "id": stage_id,
                "title": stage.title.as_deref().unwrap_or(""),
                "type": stage.kind.as_str(),
                "userActionRequired": stage.user_action_required.unwrap_or(false),
                "temperatureBulbs": temperature_bulbs_json(stage),
                "heatingElements": heating_elements_json(stage),
                "fan": { "speed": stage.fan_speed },
                "vent": { "open": stage.vent_open.unwrap_or(false) },
                "stageTransitionType": transition_type,
            });

            if let Some(duration) = stage.duration_secs {
                stage_obj["timerAdded"] = serde_json::json!(true);
                stage_obj["timer"] = serde_json::json!({ "initial": duration });
            }

            stage_obj
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        restore_end_flags, setpoint_celsius, stage_from_json, start_stages_json, with_bulbs_mode,
        with_steam, WET_BULB_HUMIDITY_PCT,
    };

    #[test]
    fn a_fahrenheit_setpoint_keeps_its_precision() {
        let sp = serde_json::json!({ "celsius": 204, "fahrenheit": 400 });
        assert_eq!(setpoint_celsius(&sp), Some(204.4));
    }

    #[test]
    fn celsius_wins_when_fahrenheit_is_missing_or_disagrees() {
        assert_eq!(
            setpoint_celsius(&serde_json::json!({ "celsius": 180 })),
            Some(180.0)
        );
        let odd = serde_json::json!({ "celsius": 180, "fahrenheit": 400 });
        assert_eq!(setpoint_celsius(&odd), Some(180.0));
    }

    #[test]
    fn a_reported_stage_gets_back_the_end_it_was_sent_with() {
        let mut timed = stage_from_json(&serde_json::json!({
            "type": "cook",
            "timer": { "initial": 600 },
            "temperatureProbe": { "setpoint": { "celsius": 60 } },
        }));
        restore_end_flags(&mut timed);
        assert_eq!(
            (timed.timer_added, timed.probe_added),
            (Some(true), Some(false))
        );

        let mut probed = stage_from_json(&serde_json::json!({
            "type": "cook",
            "temperatureProbe": { "setpoint": { "celsius": 60 } },
        }));
        restore_end_flags(&mut probed);
        assert_eq!(
            (probed.timer_added, probed.probe_added),
            (Some(false), Some(true))
        );

        let mut preheat = stage_from_json(&serde_json::json!({
            "type": "preheat",
            "temperatureProbe": { "setpoint": { "celsius": 60 } },
        }));
        restore_end_flags(&mut preheat);
        assert_eq!((preheat.timer_added, preheat.probe_added), (None, None));
    }

    #[test]
    fn a_bulb_mode_switch_moves_the_steam_to_the_new_steam_mode() {
        let dry = serde_json::json!({
            "type": "cook",
            "temperatureBulbs": { "mode": "dry", "dry": { "setpoint": { "celsius": 180 } } },
            "steamGenerators": { "mode": "steam-percentage", "steamPercentage": { "setpoint": 30 } },
        });
        // Dry → wet: the humidity sous vide cooks at, not 30 % humidity.
        let wet = with_bulbs_mode(&dry, "wet", 65.0);
        assert_eq!(wet["steamGenerators"]["mode"], "relative-humidity");
        assert_eq!(
            wet["steamGenerators"]["relativeHumidity"]["setpoint"],
            WET_BULB_HUMIDITY_PCT
        );
        // Wet → wet keeps the humidity it had.
        let wet = with_steam(&wet, 80.0);
        assert_eq!(
            with_bulbs_mode(&wet, "wet", 60.0)["steamGenerators"]["relativeHumidity"]["setpoint"],
            80.0
        );
        // Wet → dry keeps the number, as a steam percentage.
        let back = with_bulbs_mode(&wet, "dry", 180.0);
        assert_eq!(back["steamGenerators"]["mode"], "steam-percentage");
        assert_eq!(back["steamGenerators"]["steamPercentage"]["setpoint"], 80.0);
    }

    #[test]
    fn a_start_steams_a_wet_bulb_stage_to_a_relative_humidity() {
        let stages: Vec<anova_oven_api::Stage> = serde_json::from_value(serde_json::json!([
            { "kind": "preheat", "temperature_c": 60.0, "temperature_bulbs_mode": "wet",
              "steam_pct": 100.0, "fan_speed": 100 },
            { "kind": "cook", "temperature_c": 180.0, "temperature_bulbs_mode": "dry",
              "steam_pct": 30.0, "fan_speed": 100 },
            { "kind": "cook", "temperature_c": 180.0, "steam_pct": 0.0, "fan_speed": 100 },
        ]))
        .unwrap();
        let json = start_stages_json(&stages);
        assert_eq!(json[0]["steamGenerators"]["mode"], "relative-humidity");
        assert_eq!(
            json[0]["steamGenerators"]["relativeHumidity"]["setpoint"],
            100.0
        );
        assert_eq!(json[1]["steamGenerators"]["mode"], "steam-percentage");
        assert_eq!(
            json[1]["steamGenerators"]["steamPercentage"]["setpoint"],
            30.0
        );
        // No steam: left out, as the iOS app does.
        assert!(json[2].get("steamGenerators").is_none());
        // Read back as the oven echoes it, the steam is the same.
        assert_eq!(stage_from_json(&json[0]).steam_pct, 100.0);
    }
}
