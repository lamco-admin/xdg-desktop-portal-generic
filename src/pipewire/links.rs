//! Whether each stream's consumer is taking frames, read from the stream's
//! links.
//!
//! From `PipeWire` 1.6 a consumer that pauses or leaves can leave the stream
//! that fed it streaming, its buffers still coming back; only the link between
//! them says so.
//!
//! The links are followed on a connection and thread of their own: Following
//! them on the streams' connection stopped that thread when a consumer
//! connected (seen on `PipeWire` 1.6).

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use pipewire::{
    core::CoreBox,
    link::{Link, LinkListener, LinkState},
    loop_::Timeout,
    properties::PropertiesBox,
    registry::{GlobalObject, RegistryBox},
    types::ObjectType,
};

use super::Signals;

/// Each link's producing node and whether it's carrying frames, once the link
/// has said.
type States = Rc<RefCell<HashMap<u32, (u32, bool)>>>;

/// Follows every link on the `PipeWire` daemon.
pub(super) struct LinkWatch<'core> {
    registry: RegistryBox<'core>,
    _listener: pipewire::registry::Listener,
    /// Links announced and not yet bound.
    announced: Rc<RefCell<Vec<GlobalObject<PropertiesBox>>>>,
    /// Globals removed since the last look.
    removed: Rc<RefCell<Vec<u32>>>,
    bound: HashMap<u32, (LinkListener, Link)>,
    states: States,
    /// The nodes that have produced for a link.
    linked: std::collections::HashSet<u32>,
    changed: Rc<Cell<bool>>,
}

impl<'core> LinkWatch<'core> {
    pub(super) fn new(core: &'core CoreBox<'_>) -> Result<Self, pipewire::Error> {
        let registry = core.get_registry()?;
        let announced = Rc::new(RefCell::new(Vec::new()));
        let removed = Rc::new(RefCell::new(Vec::new()));
        let (new_links, gone) = (Rc::clone(&announced), Rc::clone(&removed));
        let listener = registry
            .add_listener_local()
            .global(move |global| {
                if global.type_ == ObjectType::Link {
                    new_links.borrow_mut().push(global.to_owned());
                }
            })
            .global_remove(move |id| gone.borrow_mut().push(id))
            .register();
        Ok(Self {
            registry,
            _listener: listener,
            announced,
            removed,
            bound: HashMap::new(),
            states: States::default(),
            linked: std::collections::HashSet::new(),
            changed: Rc::default(),
        })
    }

    /// Take up what the daemon announced. Returns whether any link changed.
    pub(super) fn update(&mut self) -> bool {
        for global in self.announced.borrow_mut().drain(..) {
            let id = global.id;
            let link: Link = match self.registry.bind(&global) {
                Ok(link) => link,
                Err(e) => {
                    tracing::debug!(id, error = %e, "Can't follow a link");
                    continue;
                }
            };
            let (states, changed) = (Rc::clone(&self.states), Rc::clone(&self.changed));
            let listener = link
                .add_listener_local()
                .info(move |info| {
                    let active = matches!(info.state(), LinkState::Active);
                    let entry = (info.output_node_id(), active);
                    if states.borrow_mut().insert(id, entry) != Some(entry) {
                        changed.set(true);
                    }
                })
                .register();
            self.bound.insert(id, (listener, link));
        }
        for id in self.removed.borrow_mut().drain(..) {
            if self.bound.remove(&id).is_some() && self.states.borrow_mut().remove(&id).is_some() {
                self.changed.set(true);
            }
        }
        self.linked
            .extend(self.states.borrow().values().map(|&(producer, _)| producer));
        self.changed.replace(false)
    }

    /// Whether `node` has had a consumer and none takes its frames now.
    pub(super) fn is_untaken(&self, node: u32) -> bool {
        self.linked.contains(&node) && !any_active(self.states.borrow().values().copied(), node)
    }
}

/// Follow the links until `running` says to stop, telling each of `signals`'
/// streams whether its consumer has paused.
pub(super) fn follow(signals: &Signals, running: &Arc<AtomicBool>) -> Result<(), pipewire::Error> {
    let mainloop = pipewire::main_loop::MainLoopBox::new(None)?;
    let context = pipewire::context::ContextBox::new(mainloop.loop_(), None)?;
    let core = context.connect(None)?;
    let mut links = LinkWatch::new(&core)?;
    while running.load(Ordering::Relaxed) {
        mainloop
            .loop_()
            .iterate(Timeout::Finite(Duration::from_millis(50)));
        if links.update()
            && let Ok(signals) = signals.lock()
        {
            for (&node_id, shared) in signals.iter() {
                shared.set_untaken(links.is_untaken(node_id));
            }
        }
    }
    Ok(())
}

/// Whether `node` produces for an active one of `links`, as
/// `(producer, active)`.
fn any_active(mut links: impl Iterator<Item = (u32, bool)>, node: u32) -> bool {
    links.any(|(producer, active)| producer == node && active)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_node_is_taken_while_one_of_its_links_is_active() {
        let active = |links: &[(u32, bool)]| any_active(links.iter().copied(), 7);
        assert!(!active(&[]));
        assert!(!active(&[(8, true), (7, false)]));
        assert!(active(&[(7, false), (7, true)]));
    }
}
