use super::*;
use ai_personas::neural::live::RunnerObservation;

#[derive(Clone, Copy)]
pub(super) enum Observation<'a> {
    Call(&'a Value),
    UnresolvedCall(&'a Value),
    Tool(&'a Value),
}

impl<'a> Observation<'a> {
    fn record(self) -> &'a Value {
        match self {
            Self::Call(record) | Self::UnresolvedCall(record) | Self::Tool(record) => record,
        }
    }

    fn unresolved(self) -> bool {
        matches!(self, Self::UnresolvedCall(_))
            || matches!(self, Self::Tool(tool) if tool["state"] == "uncertain")
    }
}

fn membership_state(part: &Value, ended: bool) -> &'static str {
    if ended || part["closed_by_activity"].is_string() || part["closed_by_activity"].is_object() {
        return "Activity ended";
    }
    if part["departure"].is_string() || part["departure"].is_object() {
        return "Left activity";
    }
    if part["declined"] == true {
        return "Invitation declined";
    }
    if part["pending_resume"].is_object() {
        return "Resume requested";
    }
    if part["accepted"] != true {
        return "Invited";
    }
    match s(&part["continuation"], "kind") {
        "ready" => "Ready to continue",
        "wait" | "waiting" => "Chose to wait",
        "stop" | "stopped" => "Stopped",
        _ => "Participating",
    }
}

/// Rank a non-running, non-job scheduling control that affects `(work, persona)`.
/// Prefers `canceled` over `paused`, and within the same state prefers the most
/// specific scope (`persona:` > `work:` > `global` > `admission`), matching
/// `StageModel`, `data/status.rs`, and `home_index.rs`.
fn control_precedence(control: &Value, work: &str, persona: &str) -> Option<(u8, u8)> {
    let state = s(control, "state");
    if !matches!(state, "paused" | "canceled") {
        return None;
    }
    let scope = s(control, "scope");
    if scope.is_empty() || scope.starts_with("job:") {
        return None;
    }
    let scope_rank = if !persona.is_empty() && scope.strip_prefix("persona:") == Some(persona) {
        0
    } else if !work.is_empty() && scope.strip_prefix("work:") == Some(work) {
        1
    } else if scope == "global" {
        2
    } else if scope == "admission" {
        3
    } else {
        return None;
    };
    let severity_rank = if state == "canceled" { 0 } else { 1 };
    Some((severity_rank, scope_rank))
}

impl App {
    pub(super) fn observed_projects(&self, actor: &str) -> BTreeMap<&str, Vec<Observation<'_>>> {
        let mut projects: BTreeMap<&str, Vec<Observation<'_>>> = BTreeMap::new();
        for observation in self
            .snapshot
            .active
            .iter()
            .map(Observation::Call)
            .chain(
                self.snapshot
                    .uncertain_calls
                    .iter()
                    .map(Observation::UnresolvedCall),
            )
            .chain(self.snapshot.active_effects.iter().map(Observation::Tool))
        {
            let record = observation.record();
            if s(record, "actor") != actor {
                continue;
            }
            projects
                .entry(s(record, "work"))
                .or_default()
                .push(observation);
        }
        // Admission can precede preparation of the first call or tool row.
        if let RunnerObservation::Observed { workers, .. } = &self.runner_observation {
            if let Some(work) = workers.get(actor) {
                projects.entry(work.as_str()).or_default();
            }
        }
        projects
    }

    pub(super) fn work_observations(
        &self,
        ui: &mut Ui,
        actor: &str,
        work: &str,
        observations: &[Observation<'_>],
        now: i64,
    ) -> Option<String> {
        let worker = self.runner_observation.has_worker(work, actor);
        if worker && observations.iter().all(|o| o.unresolved()) {
            ui.horizontal(|ui| {
                design::pill_tag(ui, "Admitted by runner", TEAL, false, true);
            });
        }
        let mut resource = None;
        for (n, observation) in observations.iter().enumerate() {
            if n > 0 {
                ui.add_space(4.0_f32);
            }
            ui.push_id(("observation", s(observation.record(), "id")), |ui| {
                observation_line(ui, *observation, now, worker, &mut resource);
            });
        }
        resource
    }

    pub(super) fn home_membership_state(&self, part: &Value) -> &'static str {
        let ended = self
            .home_index
            .activity(s(part, "work"))
            .is_some_and(|w| w.phase == "dissolved");
        membership_state(part, ended)
    }


    pub(super) fn effective_control_for<'a>(
        &'a self,
        work: &str,
        persona: &str,
    ) -> Option<&'a Value> {
        self.records("controls")
            .iter()
            .filter_map(|control| {
                control_precedence(control, work, persona).map(|rank| (rank, control))
            })
            .min_by_key(|&(rank, _)| rank)
            .map(|(_, control)| control)
    }

    pub(super) fn membership_summary(&self, part: &Value) -> String {
        let work = s(part, "work");
        let id = s(part, "persona");
        let state = self.home_membership_state(part);
        let control = self.effective_control_for(work, id);
        let mut text = state.to_owned();
        if matches!(
            state,
            "Chose to wait" | "Ready to continue" | "Resume requested" | "Invited" | "Participating"
        ) {
            if let Some(control) = control {
                text.push_str(&format!("  ·  Scheduling {}", s(control, "state")));
            }
        }
        text
    }

}

fn observation_line(
    ui: &mut Ui,
    observation: Observation<'_>,
    now: i64,
    worker: bool,
    resource: &mut Option<String>,
) {
    let p = theme::palette(ui);
    let muted = |ui: &mut Ui, text: String| ui.label(RichText::new(text).small().color(p.muted));
    match observation {
        Observation::Call(call) => {
            let state = s(call, "state");
            let is_live = worker && !matches!(state, "prepared" | "probe_prepared");
            let badge = if is_live { TEAL } else { p.muted };
            ui.horizontal_wrapped(|ui| {
                design::pill_tag(ui, live_board::call_stage(call, now, worker), badge, false, is_live);
            });
            live_board::prepared_selection(ui, call);
            if let (Some(bytes), Some(at)) =
                (call["stream_bytes"].as_u64(), call["observed_at"].as_i64())
            {
                muted(
                    ui,
                    format!(
                        "{} received  ·  {}  ·  {} ago",
                        super::size(bytes),
                        time_label(at),
                        live_board::age(now.saturating_sub(at))
                    ),
                )
                .on_hover_text(format!(
                    "{} bytes observed at {}\n{}",
                    number(bytes),
                    time_label(at),
                    s(call, "id")
                ));
            } else if let Some(at) = call["created"].as_i64() {
                let when = format!("Prepared {} ago", live_board::age(now.saturating_sub(at)));
                let text = if matches!(state, "dispatched" | "probe_dispatched") {
                    format!("{when}  ·  No response bytes observed")
                } else {
                    when
                };
                muted(ui, text).on_hover_text(format!(
                    "Prepared at {}\n{}",
                    time_label(at),
                    s(call, "id")
                ));
            }
            live_board::draft::home_reply(ui, call, worker);
        }
        Observation::UnresolvedCall(call) => {
            ui.horizontal_wrapped(|ui| {
                design::pill_tag(
                    ui,
                    live_board::call_stage(call, now, false),
                    theme::ACCENT,
                    false,
                    false,
                );
            });
            if let Some(at) = call["updated"].as_i64() {
                muted(
                    ui,
                    format!("Recorded {} ago", live_board::age(now.saturating_sub(at))),
                )
                .on_hover_text(format!("{}\n{}", time_label(at), s(call, "id")));
            }
        }
        Observation::Tool(tool) => {
            let label = live_board::effect_stage(tool, worker);
            let is_live = worker && s(tool, "state") == "dispatched";
            let tint = match s(tool, "state") {
                "uncertain" => theme::ACCENT,
                "dispatched" if worker => TEAL,
                _ => p.muted,
            };
            ui.horizontal_wrapped(|ui| {
                design::pill_tag(ui, label, tint, false, is_live);
                if let Some(reference) = tool["job"].as_str().or(tool["operation"].as_str()) {
                    if ui
                        .link(RichText::new(s(tool, "tool")).small())
                        .on_hover_text(reference)
                        .clicked()
                    {
                        *resource = Some(reference.into());
                    }
                } else {
                    muted(ui, s(tool, "tool").into());
                }
            });
            if let Some(reference) = live_board::foreground_details(ui, tool, now) {
                *resource = Some(reference);
            }
            if let Some(at) = tool["started"].as_i64() {
                muted(
                    ui,
                    format!("Started {} ago", live_board::age(now.saturating_sub(at))),
                )
                .on_hover_text(time_label(at));
            }
            if !tool["cancellation"].is_null() {
                muted(ui, "Cancellation requested".into());
            }
        }
    }
}
