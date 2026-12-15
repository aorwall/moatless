//! Routing a Loop Task's next turn around a harness that is cooling down.
//!
//! [`fall_back_to_other_agent`](crate::event_handler::agent_fallback) records
//! a cooldown when a harness refuses a turn. Every Loop delivery passes
//! through [`LoopTurnAcceptor`], which moves the Task off its harness while
//! that harness cools down, and back to its home once the home serves again,
//! so a firing never spends a turn on an agent already known to refuse it.
//!
//! A Task's home is the agent it was given: by its Loop, by the Loop's choice
//! for this event (the review gate names an agent per head), or by a person's
//! switch. Only a platform switch moves a Task away from home, and the Task's
//! own switch events record where it left ([`TaskSwitchService::home`]), so
//! the Loop's agent never decides where a Task returns.
//!
//! [`TaskSwitchService::home`]: moatless_tasks::task::switch::TaskSwitchService::home

use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
use moatless_ports::task::{InboundTurn, MessageAcceptor};
use moatless_tasks::task::models::TaskStatus;
use moatless_tasks::task::switch::SwitchNote;
use moatless_types::access_control::ScopeContext;
use moatless_types::agent::Harness;
use moatless_types::store::StoreError;

use crate::event_handler::agent_fallback::{
    FallbackPorts, cooling_until, fallback_model, label, run_as_user, serving, switch,
};

/// Where a Loop Task's next turn runs.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Route {
    Stay,
    /// From `from` onto `harness`, while `from` cools down until `until`.
    Around {
        from: Harness,
        harness: Harness,
        until: DateTime<Utc>,
    },
    /// Back onto the Task's home, whose cooldown has ended.
    Back,
}

/// What decides a [`Route`], read from the Task, its switch events and the
/// cooldowns.
#[derive(Debug)]
pub(crate) struct RouteFacts<'a> {
    pub task_harness: Harness,
    /// The harness a platform switch moved the Task off; `None` while the Task
    /// runs the agent it was given.
    pub home: Option<Harness>,
    /// Until when `home` cools down for the run-as user.
    pub home_cooling_until: Option<DateTime<Utc>>,
    /// Until when the Task's own harness cools down for the run-as user.
    pub task_cooling_until: Option<DateTime<Utc>>,
    /// `AGENT_FALLBACK_ORDER`'s targets for the Task's harness, in order.
    pub task_targets: &'a [Harness],
    /// Which of `task_targets` cool down for the run-as user.
    pub cooling: &'a [Harness],
}

/// A Task away from home returns once its home serves, and otherwise stays
/// where the platform put it. A Task at home stays while its harness serves
/// and moves to that harness's first serving fallback while it cools down.
pub(crate) fn route(facts: &RouteFacts<'_>) -> Route {
    match facts.home {
        Some(home) if home != facts.task_harness => match facts.home_cooling_until {
            Some(_) => Route::Stay,
            None => Route::Back,
        },
        _ => match facts.task_cooling_until {
            Some(until) => around(facts.task_harness, facts.task_targets, facts.cooling, until),
            None => Route::Stay,
        },
    }
}

/// Onto the first of `targets` that serves. None serving stays: `from` may
/// serve sooner than a fallback.
fn around(from: Harness, targets: &[Harness], cooling: &[Harness], until: DateTime<Utc>) -> Route {
    match serving(targets, cooling).first() {
        Some(&harness) => Route::Around {
            from,
            harness,
            until,
        },
        None => Route::Stay,
    }
}

/// The [`MessageAcceptor`] every Loop delivery uses: routes the Task by
/// [`route`], then accepts the turn. A failed read or switch is logged and the
/// turn is still accepted, on whichever agent the Task holds.
pub struct LoopTurnAcceptor {
    ports: FallbackPorts,
}

impl LoopTurnAcceptor {
    pub fn new(ports: FallbackPorts) -> Self {
        Self { ports }
    }

    async fn route_task(&self, task_id: &str) {
        #[expect(
            clippy::disallowed_methods,
            reason = "a Loop delivery runs as the platform"
        )]
        let system = ScopeContext::system();
        let task = match self.ports.tasks.find_by_id(task_id, &system).await {
            Ok(Some(task)) if task.status != TaskStatus::Closed => task,
            Ok(_) => return,
            Err(error) => {
                tracing::warn!(task_id, %error, "Agent circuit could not read the task");
                return;
            }
        };
        let Some(loop_id) = task.loop_id.as_deref() else {
            return;
        };
        let choice = match self.ports.loops.agent_choice(loop_id).await {
            Ok(Some(choice)) if choice.fallback_to_other_agent => choice,
            Ok(_) => return,
            Err(error) => {
                tracing::warn!(task_id, loop_id, %error, "Agent circuit could not read the loop");
                return;
            }
        };
        let Some(user) = run_as_user(&task) else {
            return;
        };
        let home = match self.ports.task_switch.home(task_id).await {
            Ok(home) => home,
            Err(error) => {
                tracing::warn!(task_id, %error, "Agent circuit could not read the task's switches");
                return;
            }
        };
        let task_harness = task.agent_profile.harness();
        let task_targets = self.ports.order.targets(task_harness);
        let mut cooling = Vec::new();
        for &target in task_targets {
            if cooling_until(&self.ports, &user, target).await.is_some() {
                cooling.push(target);
            }
        }
        let home_harness = home.as_ref().map(|home| home.profile.harness());
        let home_cooling_until = match home_harness {
            Some(harness) => cooling_until(&self.ports, &user, harness).await,
            None => None,
        };
        let facts = RouteFacts {
            task_harness,
            home: home_harness,
            home_cooling_until,
            task_cooling_until: cooling_until(&self.ports, &user, task_harness).await,
            task_targets,
            cooling: &cooling,
        };
        let (profile, model, summary) = match (route(&facts), home) {
            (Route::Stay, _) => return,
            (
                Route::Around {
                    from,
                    harness,
                    until,
                },
                _,
            ) => {
                let sandbox_id = task.sandbox_id();
                let profile = match self
                    .ports
                    .task_switch
                    .profile_for(Some(sandbox_id), harness)
                    .await
                {
                    Ok(profile) => profile,
                    Err(error) => {
                        tracing::warn!(task_id, %error, "Agent circuit found no profile");
                        return;
                    }
                };
                let summary = format!(
                    "Switched from {} to {}: {} is cooling down until {}",
                    label(from),
                    label(harness),
                    label(from),
                    until.to_rfc3339_opts(SecondsFormat::Secs, true),
                );
                (
                    profile,
                    fallback_model(harness).map(str::to_string),
                    summary,
                )
            }
            (Route::Back, Some(home)) => {
                // A switch recorded before its event carried the model: the
                // Loop's model when home is the Loop's agent, else the default.
                let model = if home.model_known {
                    home.model
                } else if home.profile == choice.agent_profile {
                    choice.model.clone()
                } else {
                    None
                };
                let summary = format!(
                    "Switched back to {}: its cooldown ended",
                    label(home.profile.harness())
                );
                (home.profile, model, summary)
            }
            (Route::Back, None) => return,
        };
        let note = SwitchNote {
            summary: &summary,
            turn_number: None,
        };
        let run_as = ScopeContext::user(user);
        match switch(
            &self.ports,
            task_id,
            profile,
            model.as_deref(),
            &run_as,
            &note,
        )
        .await
        {
            Ok(_) => tracing::info!(task_id, %profile, "Agent circuit switched the task"),
            Err(error) => {
                tracing::warn!(task_id, %profile, %error, "Agent circuit could not switch the task");
            }
        }
    }
}

#[async_trait]
impl MessageAcceptor for LoopTurnAcceptor {
    async fn accept(&self, turn: InboundTurn) -> Result<(), StoreError> {
        self.route_task(&turn.task_id).await;
        self.ports.message_send.accept(turn).await
    }
}

#[cfg(test)]
mod tests {
    use chrono::Duration;

    use super::*;

    const ACP_TARGETS: &[Harness] = &[Harness::ClaudeCode, Harness::Codex];

    fn later() -> DateTime<Utc> {
        Utc::now() + Duration::hours(1)
    }

    /// A Task on `task_harness` that the platform has not moved.
    fn at_home(task_harness: Harness, cooling: bool) -> RouteFacts<'static> {
        RouteFacts {
            task_harness,
            home: None,
            home_cooling_until: None,
            task_cooling_until: cooling.then(later),
            task_targets: ACP_TARGETS,
            cooling: &[],
        }
    }

    /// A Task the platform moved from `home` onto `task_harness`.
    fn moved(home: Harness, task_harness: Harness, home_cooling: bool) -> RouteFacts<'static> {
        RouteFacts {
            task_harness,
            home: Some(home),
            home_cooling_until: home_cooling.then(later),
            task_cooling_until: None,
            task_targets: &[],
            cooling: &[],
        }
    }

    #[test]
    fn a_turn_for_a_cooling_agent_goes_to_its_first_serving_fallback() {
        let first = at_home(Harness::Acp, true);
        let until = first.task_cooling_until.expect("cooling");
        assert_eq!(
            route(&first),
            Route::Around {
                from: Harness::Acp,
                harness: Harness::ClaudeCode,
                until
            }
        );
        assert_eq!(fallback_model(Harness::ClaudeCode), Some("opus"));

        let claude_cooling = [Harness::ClaudeCode];
        let second = RouteFacts {
            cooling: &claude_cooling,
            ..at_home(Harness::Acp, true)
        };
        assert!(matches!(
            route(&second),
            Route::Around {
                from: Harness::Acp,
                harness: Harness::Codex,
                ..
            }
        ));
    }

    #[test]
    fn every_fallback_cooling_leaves_the_task_where_it_is() {
        let facts = RouteFacts {
            cooling: ACP_TARGETS,
            ..at_home(Harness::Acp, true)
        };
        assert_eq!(route(&facts), Route::Stay);
    }

    #[test]
    fn a_task_the_platform_moved_returns_once_its_home_serves() {
        for task_harness in ACP_TARGETS {
            assert_eq!(
                route(&moved(Harness::Acp, *task_harness, false)),
                Route::Back
            );
            assert_eq!(
                route(&moved(Harness::Acp, *task_harness, true)),
                Route::Stay
            );
        }
    }

    #[test]
    fn a_task_back_at_home_stays_while_it_serves() {
        assert_eq!(route(&at_home(Harness::Acp, false)), Route::Stay);
        assert_eq!(
            route(&moved(Harness::Acp, Harness::Acp, false)),
            Route::Stay
        );
    }

    /// The review gate's case: a Claude Code Loop whose Task starts on Codex,
    /// picked per head. Codex is Claude Code's fallback, which the circuit
    /// once read as a cooldown switch and undid on the first turn.
    #[test]
    fn a_task_given_its_loops_fallback_agent_stays_there() {
        let facts = RouteFacts {
            task_targets: &[Harness::ClaudeCode],
            ..at_home(Harness::Codex, false)
        };
        assert_eq!(route(&facts), Route::Stay);
    }

    #[test]
    fn a_task_started_on_another_cooling_agent_goes_to_that_agents_fallback() {
        let facts = at_home(Harness::Acp, true);
        let until = facts.task_cooling_until.expect("cooling");
        assert_eq!(
            route(&facts),
            Route::Around {
                from: Harness::Acp,
                harness: Harness::ClaudeCode,
                until
            }
        );
    }

    #[test]
    fn a_task_a_person_moved_is_left_alone() {
        for task_harness in [Harness::Pi, Harness::Codex, Harness::ClaudeCode] {
            let facts = RouteFacts {
                task_targets: &[],
                ..at_home(task_harness, false)
            };
            assert_eq!(route(&facts), Route::Stay, "{task_harness}");
        }
    }
}
