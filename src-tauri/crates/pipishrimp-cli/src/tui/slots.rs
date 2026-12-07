//! The configured worker slots (four roles, then the profiles) and how live workers fill them.
//! Pure data: the graph draws a dim "standby" node for every slot nobody is working in.

use pipishrimp_protocol::{AgentRole, OrchestratorConfig};

use super::agents::{role_name, Worker};

const ROLES: [AgentRole; 4] = [
    AgentRole::Explore,
    AgentRole::Code,
    AgentRole::Review,
    AgentRole::General,
];

/// One place a worker can go: a role, or a named profile.
#[derive(Debug, Clone, PartialEq)]
pub struct Slot {
    /// Role name, or the profile name.
    pub key: String,
    pub role: AgentRole,
    /// Model assigned to this slot; `None` = inherit.
    pub model: Option<String>,
    pub is_profile: bool,
}

impl Slot {
    /// Tab of the orchestrator panel for this slot (`main` = 0, `subs` = 1, then the slots).
    pub fn tab(index: usize) -> usize {
        2 + index
    }
}

/// The four roles in fixed order, then the profiles alphabetically.
pub fn slots(cfg: &OrchestratorConfig) -> Vec<Slot> {
    let roles = ROLES.iter().map(|&role| Slot {
        key: role_name(role).to_string(),
        role,
        model: cfg.worker_models.get(role_name(role)).cloned(),
        is_profile: false,
    });
    let profiles = cfg.worker_profiles.iter().map(|(name, p)| Slot {
        key: name.clone(),
        role: p.role,
        model: match &p.agent {
            Some(a) => Some(format!("{}{a}", pipishrimp_protocol::EXTERNAL_AGENT_PREFIX)),
            None => p.model.clone(),
        },
        is_profile: true,
    });
    roles.chain(profiles).collect()
}

/// A node of the graph: a standby slot or a live worker (indices into the inputs of `merge`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Item {
    Ghost(usize),
    Live(usize),
}

/// One item per slot (its live worker when there is one: the first running worker of that
/// slot, else the latest), then every other worker in spawn order.
pub fn merge(slots: &[Slot], workers: &[Worker]) -> Vec<Item> {
    let mut used = vec![false; workers.len()];
    let mut items: Vec<Item> = slots
        .iter()
        .enumerate()
        .map(|(si, s)| {
            let mine = |w: &Worker| w.profile.is_some() == s.is_profile && w.label() == s.key;
            let pick = workers
                .iter()
                .position(|w| mine(w) && w.running())
                .or_else(|| workers.iter().rposition(mine));
            match pick {
                Some(wi) => {
                    used[wi] = true;
                    Item::Live(wi)
                }
                None => Item::Ghost(si),
            }
        })
        .collect();
    items.extend((0..workers.len()).filter(|&i| !used[i]).map(Item::Live));
    items
}

#[cfg(test)]
mod tests {
    use super::*;
    use pipishrimp_protocol::WorkerProfile;

    fn profile(role: AgentRole, model: Option<&str>) -> WorkerProfile {
        WorkerProfile {
            role,
            model: model.map(str::to_string),
            prompt: None,
            agent: None,
        }
    }

    fn cfg() -> OrchestratorConfig {
        let mut c = OrchestratorConfig::default();
        c.worker_models.insert("code".into(), "sonnet".into());
        c.worker_profiles
            .insert("tester".into(), profile(AgentRole::Review, Some("haiku")));
        c.worker_profiles
            .insert("runner".into(), profile(AgentRole::General, None));
        c
    }

    fn worker(id: &str, role: AgentRole, profile: Option<&str>) -> Worker {
        let mut w = Worker::new(id, "", role, "m", "t");
        w.profile = profile.map(str::to_string);
        w
    }

    #[test]
    fn four_roles_then_profiles_alphabetically() {
        let s = slots(&cfg());
        let keys: Vec<&str> = s.iter().map(|x| x.key.as_str()).collect();
        assert_eq!(
            keys,
            ["explore", "code", "review", "general", "runner", "tester"]
        );
        assert_eq!(s[1].model.as_deref(), Some("sonnet"));
        assert!(s[0].model.is_none() && s[4].model.is_none(), "inherit");
        assert_eq!(s[5].model.as_deref(), Some("haiku"));
        assert_eq!(s[5].role, AgentRole::Review);
        assert!(!s[3].is_profile && s[4].is_profile);
        assert_eq!(slots(&OrchestratorConfig::default()).len(), 4);
        assert_eq!(Slot::tab(0), 2);
    }

    #[test]
    fn idle_is_all_ghosts() {
        let s = slots(&cfg());
        let m = merge(&s, &[]);
        assert_eq!(m, (0..6).map(Item::Ghost).collect::<Vec<_>>());
    }

    #[test]
    fn a_worker_replaces_its_ghost_by_role_or_profile() {
        let s = slots(&cfg());
        let ws = [
            worker("a", AgentRole::Code, None),
            // a review-role worker spawned from the tester profile fills `tester`, not `review`
            worker("b", AgentRole::Review, Some("tester")),
        ];
        let m = merge(&s, &ws);
        assert_eq!(m[0], Item::Ghost(0));
        assert_eq!(m[1], Item::Live(0));
        assert_eq!(m[2], Item::Ghost(2));
        assert_eq!(m[5], Item::Live(1));
        assert_eq!(m.len(), 6);
    }

    #[test]
    fn extras_are_appended_and_running_wins_the_slot() {
        let s = slots(&cfg());
        let mut done = worker("a", AgentRole::Explore, None);
        done.status = pipishrimp_protocol::AgentStatus::Done;
        let ws = [
            done,
            worker("b", AgentRole::Explore, None),
            worker("c", AgentRole::Explore, None),
            worker("d", AgentRole::Code, Some("gone")),
        ];
        let m = merge(&s, &ws);
        assert_eq!(m[0], Item::Live(1), "first running worker");
        assert_eq!(&m[6..], [Item::Live(0), Item::Live(2), Item::Live(3)]);
        // without slots (mode off) the workers keep their order
        assert_eq!(merge(&[], &ws), (0..4).map(Item::Live).collect::<Vec<_>>());
    }
}
