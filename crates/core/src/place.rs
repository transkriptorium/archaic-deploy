//! Placement: which card and port each wanted deployment gets.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path};

use crate::{
    ConfigError, ContainerState, Deployment, DeploymentName, FleetFile, GpuFraction, HostName,
    Live, MaxModelLen, ModelId, Mount, PATH_PLACEHOLDER, Placement, PolicyKind, Port, ServiceKind,
    ServiceSettings, Settings, VllmEntry, VllmSettings, Wanted, WantedEntry, hash_of,
    validate_deployment,
};

#[derive(Debug, thiserror::Error)]
pub enum PlaceError {
    #[error(
        "{name} needs {needs_mib} MiB but the best card has {best_remaining_mib} MiB left, short by {short_by_mib} MiB"
    )]
    DoesNotFit {
        name: DeploymentName,
        needs_mib: u64,
        best_remaining_mib: u64,
        short_by_mib: u64,
    },
    #[error("pin for {name} on {host}: {reason}")]
    PinConflict {
        name: DeploymentName,
        host: HostName,
        reason: String,
    },
    #[error("{name}: no card in the hosts file")]
    NoCards { name: DeploymentName },
    #[error("{name}: no fraction tier of {model} applies to any candidate card")]
    NoTier {
        name: DeploymentName,
        model: ModelId,
    },
    #[error("{name}: a vllm deployment without a model, or a service without its entry")]
    BadWanted { name: DeploymentName },
    #[error("{name}: it runs a model, and its machine has no folder for models (`model_root`)")]
    NoModelRoot { name: DeploymentName },
    #[error("{name}: mount {path} is outside the mount roots of {host}")]
    MountOutsideRoots {
        name: DeploymentName,
        host: HostName,
        path: String,
    },
    #[error(
        "{name}: no free port in the range of {host}; the containers that still run there keep theirs until {name} is ready, so make the range wider or stop one of them first"
    )]
    PortsExhausted {
        name: DeploymentName,
        host: HostName,
    },
    #[error("{name}: a context of {tokens} tokens is not representable")]
    ContextTooLarge { name: DeploymentName, tokens: u64 },
    #[error(transparent)]
    Invalid(#[from] ConfigError),
}

#[derive(Debug, Clone, PartialEq)]
pub struct CardBudget {
    pub host: HostName,
    pub gpu: u32,
    pub total_mib: u64,
    pub always_on_mib: u64,
    /// (name, request, fits when started alone beside the always-on set)
    pub on_demand: Vec<(DeploymentName, u64, bool)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Placed {
    pub deployments: Vec<Deployment>,
    pub budgets: Vec<CardBudget>,
}

/// The tier with the largest `min_card_mib <= total` wins, by value.
fn fraction_for(e: &VllmEntry, total: u64) -> Option<GpuFraction> {
    e.fractions
        .iter()
        .filter(|t| t.min_card_mib <= total)
        .max_by_key(|t| t.min_card_mib)
        .map(|t| t.fraction)
}

fn want(w: &Wanted, total: u64) -> Option<u64> {
    match &w.entry {
        WantedEntry::Vllm(e) => {
            fraction_for(e, total).map(|f| (f64::from(f.into_inner()) * total as f64).ceil() as u64)
        }
        WantedEntry::Service(s) => Some(u64::from(s.gpu_memory_mib)),
    }
}

/// vLLM: `ceil(fraction x total)` for the tier of that card (as `fit::requested_mib`);
/// services: `gpu_memory_mib`. A card no tier applies to gives `u64::MAX`: nothing fits.
pub fn request_mib(w: &Wanted, card_total_mib: u64) -> u64 {
    want(w, card_total_mib).unwrap_or(u64::MAX)
}

struct Card {
    host: HostName,
    gpu: u32,
    total: u64,
    /// The pseudo-slot of a card-less host: only zero-MiB services use it.
    cpu: bool,
    always: u64,
    vllm: u64,
    on_demand: Vec<(DeploymentName, u64)>,
}

impl Card {
    fn room(&self, is_vllm: bool) -> u64 {
        let r = self.total.saturating_sub(self.always);
        if is_vllm {
            r.min(self.total.saturating_sub(self.vllm))
        } else {
            r
        }
    }
}

/// A card-less slot takes a service that asks for no memory, never a model server.
fn usable(c: &Card, w: &Wanted) -> bool {
    !c.cpu || (w.service != ServiceKind::Vllm && want(w, 0) == Some(0))
}

fn is_always(w: &Wanted) -> bool {
    w.policy.kind == PolicyKind::AlwaysOn
}

/// Always-on: best fit, the usable card with the least room that still fits `w`, so whole
/// cards stay free for big models. On-demand: the most room, so it can wake beside the others;
/// a service asking no card memory needs no headroom and packs too, so a CPU node takes it
/// before any card. Ties go to the first card (host name, then GPU index).
fn pick(cards: &[Card], w: &Wanted, ok: &dyn Fn(&Card) -> bool) -> Option<usize> {
    let pack = is_always(w) || (w.service != ServiceKind::Vllm && want(w, 0) == Some(0));
    let best = |together: bool| {
        cards
            .iter()
            .enumerate()
            .filter(|(_, c)| ok(c) && usable(c, w))
            .map(|(i, c)| (i, c.room(w.service == ServiceKind::Vllm), c))
            .filter(|(_, room, c)| want(w, c.total).is_some_and(|r| r <= *room))
            // an on-demand service may be asked for while another of the card is awake: it is put where both fit, when there is such a card
            .filter(|(_, room, c)| {
                !together
                    || is_always(w)
                    || want(w, c.total).is_some_and(|r| {
                        r + c.on_demand.iter().map(|(_, m)| *m).max().unwrap_or(0) <= *room
                    })
            })
            .min_by_key(|&(i, room, _)| (if pack { room } else { u64::MAX - room }, i))
            .map(|(i, _, _)| i)
    };
    best(true).or_else(|| best(false))
}

/// (need, room) of the eligible card with the smallest positive shortfall.
fn shortfall(
    cards: &[Card],
    w: &Wanted,
    ok: &dyn Fn(&Card) -> bool,
) -> Result<(u64, u64), PlaceError> {
    let name = w.name.clone();
    let mut it = cards.iter().filter(|c| ok(c) && usable(c, w)).peekable();
    if it.peek().is_none() {
        return Err(PlaceError::NoCards { name });
    }
    let mut best: Option<(u64, u64)> = None;
    let mut tier = false;
    for c in it {
        if let Some(need) = want(w, c.total) {
            tier = true;
            let room = c.room(w.service == ServiceKind::Vllm);
            if need > room && best.is_none_or(|(n, r)| need - room < n - r) {
                best = Some((need, room));
            }
        }
    }
    match (best, &w.model) {
        (Some(b), _) => Ok(b),
        (None, Some(model)) if !tier => Err(PlaceError::NoTier {
            name,
            model: model.clone(),
        }),
        // Not reached when a pick failed: some tier card is short.
        (None, _) => Err(PlaceError::NoCards { name }),
    }
}

fn fits_error(cards: &[Card], w: &Wanted) -> PlaceError {
    match shortfall(cards, w, &|_| true) {
        Ok((needs_mib, best_remaining_mib)) => PlaceError::DoesNotFit {
            name: w.name.clone(),
            needs_mib,
            best_remaining_mib,
            short_by_mib: needs_mib.saturating_sub(best_remaining_mib),
        },
        Err(e) => e,
    }
}

/// `w` as it would run there.
fn deployment_at(w: &Wanted, fleet: &FleetFile, c: &Card, port: Port) -> Option<Deployment> {
    Some(Deployment {
        name: w.name.clone(),
        service: w.service.clone(),
        image: w.image.clone(),
        settings: settings(
            w,
            c.total,
            fleet
                .hosts
                .get(&c.host)
                .and_then(|h| h.model_root.as_deref()),
        )
        .ok()?,
        placement: Placement {
            host: c.host.clone(),
            gpu: c.gpu,
            port,
            bind: fleet.hosts.get(&c.host)?.bind,
            cpu_only: c.cpu,
        },
        policy: w.policy.clone(),
    })
}

/// The port `w` gets on this card. One whose container is there with the same content keeps that one's, whether it runs or not.
/// Any other gets the lowest of the range that nothing placed has and no other container of this fleet: until it is ready those
/// keep running beside it, the one it replaces too, and one that is still wanted keeps its own. When there is none, it takes the
/// port of the one it replaces, which then has to stop first.
fn port_for(
    w: &Wanted,
    wanted: &[Wanted],
    fleet: &FleetFile,
    c: &Card,
    used: &BTreeSet<Port>,
    live: &[Live],
) -> Option<Port> {
    let r = fleet.hosts.get(&c.host)?.ports;
    let here = || {
        let ours = |l: &&Live| l.host == c.host && l.is_ours(&fleet.fleet);
        live.iter().filter(ours)
    };
    let port = |l: &Live| l.port.and_then(|p| Port::try_new(p).ok());
    // with its port of now, its hash is that of the same content
    let same = |l: &&Live| {
        let d = port(l).and_then(|p| deployment_at(w, fleet, c, p));
        let hash = d.and_then(|d| hash_of(&d).ok());
        l.deployment == w.name && hash.is_some() && l.spec_hash == hash
    };
    // a dead one of an earlier version may stand beside the one that runs
    let mut alike: Vec<&Live> = here().filter(same).collect();
    alike.sort_by_key(|l| l.state != ContainerState::Running);
    let own = alike.first().copied().and_then(port);
    if let Some(p) = own.filter(|p| (r.from..=r.to).contains(p) && !used.contains(p)) {
        return Some(p);
    }
    let held: BTreeSet<Port> = here()
        .filter(|l| {
            let wanted = |l: &Live| {
                wanted
                    .iter()
                    .any(|o| o.name == l.deployment && o.name != w.name)
            };
            l.state == ContainerState::Running || wanted(l)
        })
        .filter_map(port)
        .collect();
    (r.from.into_inner()..=r.to.into_inner())
        .filter_map(|p| Port::try_new(p).ok())
        .find(|p| !used.contains(p) && !held.contains(p))
        .or_else(|| {
            here()
                .filter(|l| l.deployment == w.name)
                .filter_map(port)
                .find(|p| (r.from..=r.to).contains(p) && !used.contains(p))
        })
}

fn inside(m: &Mount, roots: &[String]) -> bool {
    let p = Path::new(&m.host_path);
    !p.components().any(|c| c == Component::ParentDir) && roots.iter().any(|r| p.starts_with(r))
}

/// Catalogue mounts with `{deployment}` expanded to this replica's name, so each replica
/// gets its own directory (`<rw root>/<deployment>`). A path without it hashes as before.
fn expand(w: &Wanted, mounts: &[Mount]) -> Vec<Mount> {
    mounts
        .iter()
        .map(|m| Mount {
            host_path: m.host_path.replace(DEPLOYMENT_PLACEHOLDER, w.name.as_ref()),
            ..m.clone()
        })
        .collect()
}

/// The folder of a model on a node, once the node has it whole: `<model root>/sha256-<hex>`.
fn weights_at(root: &str, digest: &str) -> Option<String> {
    let hex = digest.strip_prefix("sha256:")?;
    let ok = hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    ok.then(|| format!("{}/sha256-{hex}", root.trim_end_matches('/')))
}

pub(crate) fn settings(w: &Wanted, total: u64, root: Option<&str>) -> Result<Settings, PlaceError> {
    Ok(match &w.entry {
        WantedEntry::Vllm(e) => {
            let default = e.default_max_model_len.into_inner();
            let len = match w.min_context {
                Some(c) => u32::try_from(c).map(|c| c.max(default)).map_err(|_| {
                    PlaceError::ContextTooLarge {
                        name: w.name.clone(),
                        tokens: c,
                    }
                })?,
                None => default,
            };
            let bad = || PlaceError::BadWanted {
                name: w.name.clone(),
            };
            Settings::Vllm(VllmSettings {
                model: w.model.clone().ok_or_else(bad)?,
                model_path: e.model_path.clone(),
                max_model_len: MaxModelLen::try_new(len).expect("at least the default"),
                gpu_memory_utilization: fraction_for(e, total).ok_or_else(bad)?,
                max_num_seqs: e.max_num_seqs.unwrap_or(256),
                max_num_batched_tokens: None,
                limit_mm_per_prompt: e.limit_mm_per_prompt.clone(),
                extra_args: e.extra_args.clone(),
                env: e.env.clone(),
                mounts: expand(w, &e.mounts),
            })
        }
        WantedEntry::Service(s) => {
            let (mut args, mut env, mut mounts) =
                (s.args.clone(), s.env.clone(), expand(w, &s.mounts));
            if let (Some(serves), Some(digest)) = (&s.model, &w.weights) {
                let no_root = || PlaceError::NoModelRoot {
                    name: w.name.clone(),
                };
                let from = root
                    .and_then(|r| weights_at(r, digest))
                    .ok_or_else(no_root)?;
                let at = |t: &String| t.replace(PATH_PLACEHOLDER, &serves.path);
                args.extend(serves.args.iter().map(at));
                env.extend(serves.env.iter().map(|(k, v)| (k.clone(), at(v))));
                mounts.push(Mount {
                    host_path: from,
                    container_path: serves.path.clone(),
                    read_only: true,
                    scratch: false,
                });
            }
            Settings::Service(ServiceSettings {
                gpu_memory_mib: s.gpu_memory_mib,
                args,
                env,
                mounts,
                // a deployment that is made again from what it was told (no entry of the catalogue) keeps its model
                model: w.model.clone(),
                closed: s.closed,
            })
        }
    })
}

/// The placeholder a catalogue mount `host_path` may hold.
pub const DEPLOYMENT_PLACEHOLDER: &str = "{deployment}";

/// The deployments live containers already run, for `place`'s `current`: for each wanted
/// name with a live container, the card on its host whose spec hash equals the live one.
/// A drifted container matches no card and is placed afresh.
pub fn current_from_live(wanted: &[Wanted], fleet: &FleetFile, live: &[Live]) -> Vec<Deployment> {
    let mut out = Vec::new();
    for w in wanted {
        let mut own: Vec<_> = live.iter().filter(|l| l.deployment == w.name).collect();
        own.sort_by_key(|l| l.state != ContainerState::Running);
        for l in own {
            let (Some(fh), Some(hash), Some(port)) = (
                fleet.hosts.get(&l.host),
                l.spec_hash.as_deref(),
                l.port.and_then(|p| Port::try_new(p).ok()),
            ) else {
                continue;
            };
            let mut slots: Vec<_> = fh
                .gpus
                .iter()
                .map(|g| (g.index, g.total_mib, false))
                .collect();
            if slots.is_empty() {
                slots.push((0, 0, true));
            }
            let found = slots.into_iter().find_map(|(gpu, total, cpu_only)| {
                let d = Deployment {
                    name: w.name.clone(),
                    service: w.service.clone(),
                    image: w.image.clone(),
                    settings: settings(w, total, fh.model_root.as_deref()).ok()?,
                    placement: Placement {
                        host: l.host.clone(),
                        gpu,
                        port,
                        bind: fh.bind,
                        cpu_only,
                    },
                    policy: w.policy.clone(),
                };
                let h = hash_of(&d).ok()?;
                (h == hash).then_some(d)
            });
            if let Some(d) = found {
                out.push(d);
                break;
            }
        }
    }
    out
}

pub fn place(
    wanted: &[Wanted],
    fleet: &FleetFile,
    current: &[Deployment],
) -> Result<Placed, PlaceError> {
    place_beside(wanted, fleet, current, &[])
}

/// `place`, with what is on the machines now: see `port_for`.
pub fn place_beside(
    wanted: &[Wanted],
    fleet: &FleetFile,
    current: &[Deployment],
    live: &[Live],
) -> Result<Placed, PlaceError> {
    let mut cards: Vec<Card> = fleet
        .hosts
        .iter()
        .filter(|(_, fh)| !fh.draining)
        .flat_map(|(h, fh)| {
            let mut g: Vec<_> = fh.gpus.iter().collect();
            g.sort_by_key(|g| g.index);
            let mut slots: Vec<_> = g
                .into_iter()
                .map(|g| (g.index, g.total_mib, false))
                .collect();
            if slots.is_empty() {
                slots.push((0, 0, true));
            }
            slots.into_iter().map(|(gpu, total, cpu)| Card {
                host: h.clone(),
                gpu,
                total,
                cpu,
                always: 0,
                vllm: 0,
                on_demand: vec![],
            })
        })
        .collect();
    let mut used: BTreeMap<HostName, BTreeSet<Port>> = BTreeMap::new();
    let mut at: Vec<Option<(usize, Port)>> = vec![None; wanted.len()];

    // Always-on first, then by name (the order `derive` gives).
    let mut order: Vec<usize> = (0..wanted.len()).collect();
    order.sort_by_key(|&i| !is_always(&wanted[i]));

    let pins: Vec<_> = wanted
        .iter()
        .map(|w| {
            fleet.pins.iter().find(|p| {
                p.service == w.service
                    && p.model.as_ref().is_none_or(|m| Some(m) == w.model.as_ref())
                    && p.replica.is_none_or(|r| r == w.replica)
            })
        })
        .collect();

    let put = |cards: &mut Vec<Card>,
               used: &mut BTreeMap<HostName, BTreeSet<Port>>,
               at: &mut Vec<Option<(usize, Port)>>,
               i: usize,
               c: usize,
               port: Port| {
        let w = &wanted[i];
        let req = request_mib(w, cards[c].total);
        let card = &mut cards[c];
        if w.service == ServiceKind::Vllm {
            card.vllm += req;
        }
        if is_always(w) {
            card.always += req;
        } else {
            card.on_demand.push((w.name.clone(), req));
        }
        used.entry(card.host.clone()).or_default().insert(port);
        at[i] = Some((c, port));
    };

    // Pinned ports are reserved before anything is placed.
    for (i, pin) in pins.iter().enumerate() {
        if let Some(p) = pin
            && let Some(port) = p.port
            && !used.entry(p.host.clone()).or_default().insert(port)
        {
            return Err(PlaceError::PinConflict {
                name: wanted[i].name.clone(),
                host: p.host.clone(),
                reason: {
                    let n = pins
                        .iter()
                        .filter(|q| q.is_some_and(|q| std::ptr::eq(q, *p)))
                        .count();
                    if n > 1 {
                        format!("pin with port matches {n} replicas; add replica:")
                    } else {
                        format!("port {port} is pinned twice")
                    }
                },
            });
        }
    }
    for &i in &order {
        let (w, Some(pin)) = (&wanted[i], pins[i]) else {
            continue;
        };
        let ok = |c: &Card| c.host == pin.host && pin.gpu.is_none_or(|g| g == c.gpu);
        let conflict = |reason: String| PlaceError::PinConflict {
            name: w.name.clone(),
            host: pin.host.clone(),
            reason,
        };
        let Some(c) = pick(&cards, w, &ok) else {
            let (need, best) = shortfall(&cards, w, &ok)?;
            return Err(conflict(format!(
                "needs {need} MiB, best card has {best} MiB left, short by {} MiB",
                need.saturating_sub(best)
            )));
        };
        let port = match pin.port {
            Some(p) => p,
            None => port_for(
                w,
                wanted,
                fleet,
                &cards[c],
                used.entry(pin.host.clone()).or_default(),
                live,
            )
            .ok_or_else(|| PlaceError::PortsExhausted {
                name: w.name.clone(),
                host: pin.host.clone(),
            })?,
        };
        put(&mut cards, &mut used, &mut at, i, c, port);
    }

    // Always-on is settled (kept, then fitted) before on-demand, so a re-plan
    // cannot fail where a fresh plan passes.
    for class in [true, false] {
        // Keep what runs now where it still fits.
        for &i in order.iter().filter(|&&i| is_always(&wanted[i]) == class) {
            let w = &wanted[i];
            if at[i].is_some() {
                continue;
            }
            let Some(cur) = current
                .iter()
                .find(|d| d.name == w.name && d.service == w.service)
            else {
                continue;
            };
            let p = &cur.placement;
            let Some(c) = cards
                .iter()
                .position(|c| c.host == p.host && c.gpu == p.gpu)
            else {
                continue;
            };
            // its card stays, and its port when the container there is the same
            let own = |l: &Live| l.host == p.host && l.deployment == w.name;
            let port = match live.iter().any(own) {
                true => {
                    let used = used.entry(p.host.clone()).or_default();
                    port_for(w, wanted, fleet, &cards[c], used, live)
                }
                false => Some(p.port),
            };
            let Some(port) = port else { continue };
            let in_range = fleet
                .hosts
                .get(&p.host)
                .is_some_and(|h| h.ports.from <= port && port <= h.ports.to);
            let taken = used.get(&p.host).is_some_and(|s| s.contains(&port));
            let room = cards[c].room(w.service == ServiceKind::Vllm);
            if in_range && !taken && want(w, cards[c].total).is_some_and(|r| r <= room) {
                put(&mut cards, &mut used, &mut at, i, c, port);
            }
        }

        // Decreasing size: always-on (best fit) before on-demand (most room), largest first.
        let mut rest: Vec<usize> = order
            .iter()
            .copied()
            .filter(|&i| at[i].is_none() && is_always(&wanted[i]) == class)
            .collect();
        let biggest = |i: usize| {
            cards
                .iter()
                .filter_map(|c| want(&wanted[i], c.total))
                .max()
                .unwrap_or(0)
        };
        rest.sort_by_key(|&i| (!is_always(&wanted[i]), Reverse(biggest(i))));
        for i in rest {
            let w = &wanted[i];
            let Some(c) = pick(&cards, w, &|_| true) else {
                return Err(fits_error(&cards, w));
            };
            let host = cards[c].host.clone();
            let port = port_for(
                w,
                wanted,
                fleet,
                &cards[c],
                used.entry(host.clone()).or_default(),
                live,
            )
            .ok_or_else(|| PlaceError::PortsExhausted {
                name: w.name.clone(),
                host,
            })?;
            put(&mut cards, &mut used, &mut at, i, c, port);
        }
    }

    // On-demand is not reserved, but it must be able to start beside the always-on set.
    let mut budgets = Vec::new();
    for c in cards.iter().filter(|c| !c.cpu) {
        let on_demand = c
            .on_demand
            .iter()
            .map(|(n, r)| (n.clone(), *r, *r <= c.total - c.always))
            .collect::<Vec<_>>();
        if let Some((n, _, _)) = on_demand.iter().find(|(_, _, f)| !f) {
            let w = wanted
                .iter()
                .find(|w| &w.name == n)
                .expect("placed from wanted");
            return Err(PlaceError::DoesNotFit {
                name: n.clone(),
                needs_mib: request_mib(w, c.total),
                best_remaining_mib: c.total - c.always,
                short_by_mib: request_mib(w, c.total) - (c.total - c.always),
            });
        }
        budgets.push(CardBudget {
            host: c.host.clone(),
            gpu: c.gpu,
            total_mib: c.total,
            always_on_mib: c.always,
            on_demand,
        });
    }

    let hosts = fleet.hosts_map();
    let mut deployments: Vec<Deployment> = Vec::new();
    for (i, w) in wanted.iter().enumerate() {
        let (c, port) = at[i].expect("every wanted deployment was placed");
        let card = &cards[c];
        let fh = &fleet.hosts[&card.host];
        let mounts = match &w.entry {
            WantedEntry::Vllm(e) => &e.mounts,
            WantedEntry::Service(s) => &s.mounts,
        };
        if let Some(m) = mounts.iter().find(|m| !inside(m, &fh.mount_roots)) {
            return Err(PlaceError::MountOutsideRoots {
                name: w.name.clone(),
                host: card.host.clone(),
                path: m.host_path.clone(),
            });
        }
        let d = Deployment {
            name: w.name.clone(),
            service: w.service.clone(),
            image: w.image.clone(),
            settings: settings(w, card.total, fh.model_root.as_deref())?,
            placement: Placement {
                host: card.host.clone(),
                gpu: card.gpu,
                port,
                bind: fh.bind,
                cpu_only: card.cpu,
            },
            policy: w.policy.clone(),
        };
        validate_deployment(&hosts, &deployments, &d)?;
        deployments.push(d);
    }
    Ok(Placed {
        deployments,
        budgets,
    })
}
