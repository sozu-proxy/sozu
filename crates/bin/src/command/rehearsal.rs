//! The start of a proxy on a configuration file, without a proxy.
//!
//! The main process skips an entry that it refuses, and reverts one that every
//! worker refuses: it starts without it, and one line of its log says so.
//! `sozu config check` runs each entry through a [`Rehearsal`] to tell the
//! user beforehand.
//!
//! It holds no rule of its own. An entry passes the gates of
//! `load_static_config` ([`gate_file_entry`]), then the state of the main
//! process, then the router of a worker.

use std::{
    collections::{BTreeMap, HashMap},
    net::SocketAddr,
};

use sozu_command_lib::{
    proto::command::{ListenerType, RequestHttpFrontend, request::RequestType},
    response::HttpFrontend,
    state::{ClusterId, ConfigState, StateError},
};
use sozu_lib::router::{Router, RouterError};

use super::requests::gate_file_entry;

/// Why a start leaves an entry of its file out.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LeftOut {
    /// A frontend that comes before it has its route.
    Taken {
        /// The cluster of that frontend, or the first of those that share it.
        by: ClusterId,
        /// That frontend does all that this one says: nothing is lost.
        same: bool,
    },
    Refused(String),
}

/// What the main process and its workers hold after the entries that they took.
#[derive(Default)]
pub(crate) struct Rehearsal {
    state: ConfigState,
    /// The routes of the workers, by address. A listener that is left out has
    /// its router too: its own line says that its frontends are not served.
    routers: HashMap<(ListenerType, SocketAddr), Router>,
}

impl Rehearsal {
    /// Take `entry` as a start would, or say why it is left out.
    ///
    /// The entries come in the order of `Config::generate_config_messages`,
    /// which is the one of a start: the first of two frontends with one route
    /// wins. An entry that goes with another one is not left out on its own:
    /// the backends of a cluster that is, and the activation of a listener.
    pub(crate) fn take(&mut self, mut entry: RequestType) -> Result<(), LeftOut> {
        let listener = match &entry {
            RequestType::AddHttpListener(listener) => Some((ListenerType::Http, listener.address)),
            RequestType::AddHttpsListener(listener)
            | RequestType::AddHttpsListenerWithClientAuth(listener) => {
                Some((ListenerType::Https, listener.address))
            }
            RequestType::ActivateListener(_) => return Ok(()),
            _ => None,
        };
        if let Some((protocol, address)) = listener {
            self.routers.entry((protocol, address.into())).or_default();
        }

        gate_file_entry(&self.state, &mut entry)
            .map_err(|reason| LeftOut::Refused(explain(&entry, reason)))?;
        match self.state.dispatch(&entry.to_owned().into()) {
            Ok(()) => self.route(&entry),
            Err(StateError::ClusterNotFound { .. }) => Ok(()),
            Err(error) => Err(self.refused_by_the_state(&entry, &error)),
        }
    }

    /// Add a frontend to the router of its listener, as each worker does. The
    /// router compares hostnames in one form and the state as they are
    /// written, so it refuses frontends that the state takes.
    fn route(&mut self, entry: &RequestType) -> Result<(), LeftOut> {
        let Some((protocol, front)) = stored_frontend(entry) else {
            return Ok(());
        };
        let Some(router) = self.routers.get_mut(&(protocol, front.address)) else {
            return Err(LeftOut::Refused(format!(
                "no {} listener has this address",
                match protocol {
                    ListenerType::Https => "HTTPS",
                    _ => "HTTP",
                }
            )));
        };
        let Err(error) = router.add_http_front(&front) else {
            return Ok(());
        };
        let holder = self.frontends(protocol).values().find(|held| {
            let mut pair = Router::new();
            held.address == front.address
                && held.path == front.path
                && held.hostname != front.hostname
                && pair.add_http_front(held).is_ok()
                && pair.add_http_front(&front).is_err()
        });
        Err(match holder {
            Some(held) => taken_by(held, &front),
            None => LeftOut::Refused(error.to_string()),
        })
    }

    fn frontends(&self, protocol: ListenerType) -> &BTreeMap<String, HttpFrontend> {
        match protocol {
            ListenerType::Https => &self.state.https_fronts,
            _ => &self.state.http_fronts,
        }
    }

    /// Why the state refused `entry`. Its errors go to the logs, which do not
    /// show what the user wrote, so they do not say which entry was there.
    fn refused_by_the_state(&self, entry: &RequestType, error: &StateError) -> LeftOut {
        let taken = match (error, entry) {
            (StateError::Exists { .. }, RequestType::AddTcpFrontend(front)) => {
                (self.state.tcp_fronts.values().flatten())
                    .find(|held| held.address == front.address.into() && held.sni == front.sni)
                    .map(|held| LeftOut::Taken {
                        by: held.cluster_id.to_owned(),
                        same: *held.cluster_id == *front.cluster_id && held.tags == front.tags,
                    })
            }
            // Said for the same cluster with the same tags, and for no other.
            (StateError::Exists { .. }, RequestType::AddUdpFrontend(front)) => {
                Some(LeftOut::Taken {
                    by: front.cluster_id.as_str().into(),
                    same: true,
                })
            }
            (
                StateError::UdpFrontendAddressTaken {
                    current_cluster_id, ..
                },
                _,
            ) => Some(LeftOut::Taken {
                by: current_cluster_id.to_owned(),
                same: false,
            }),
            (StateError::Exists { id, .. }, _) => {
                stored_frontend(entry).and_then(|(protocol, front)| {
                    (self.frontends(protocol).get(id)).map(|held| taken_by(held, &front))
                })
            }
            _ => None,
        };
        taken.unwrap_or_else(|| LeftOut::Refused(error.to_string()))
    }
}

/// The route of `front` is the one of `held`, whose hostname may be written
/// otherwise.
fn taken_by(held: &HttpFrontend, front: &HttpFrontend) -> LeftOut {
    let front = HttpFrontend {
        hostname: held.hostname.to_owned(),
        ..front.to_owned()
    };
    LeftOut::Taken {
        // A frontend of a file always has a cluster.
        by: held.clusters().next().unwrap_or_default().into(),
        same: held.is_equivalent_to(&front),
    }
}

/// The `reason` of a gate, or a plainer one: a router without a route refuses
/// a frontend that it can read for its hostname alone, and says how long it is.
fn explain(entry: &RequestType, reason: String) -> String {
    let refusal =
        stored_frontend(entry).and_then(|(_, front)| Router::new().add_http_front(&front).err());
    match refusal {
        Some(RouterError::AddRoute(_) | RouterError::InvalidDomain { .. }) => {
            "Sōzu cannot route a request by this hostname".to_owned()
        }
        _ => reason,
    }
}

fn stored_frontend(entry: &RequestType) -> Option<(ListenerType, HttpFrontend)> {
    let (protocol, front) = http_frontend(entry)?;
    Some((protocol, front.to_owned().to_frontend().ok()?))
}

/// The frontend that `entry` adds to an HTTP or an HTTPS listener.
pub(crate) fn http_frontend(entry: &RequestType) -> Option<(ListenerType, &RequestHttpFrontend)> {
    match entry {
        RequestType::AddHttpFrontend(front)
        | RequestType::AddHttpFrontendWithSilentClose(front)
        | RequestType::AddHttpFrontendWithAnswer(front)
        | RequestType::AddHttpFrontendWithPriority(front)
        | RequestType::AddHttpFrontendWithExtendedRedirect(front)
        | RequestType::AddHttpFrontendWithHeaderPredicates(front)
        | RequestType::AddHttpFrontendWithWeightedClusters(front) => {
            Some((ListenerType::Http, front))
        }
        RequestType::AddHttpsFrontend(front)
        | RequestType::AddHttpsFrontendWithSilentClose(front)
        | RequestType::AddHttpsFrontendWithAnswer(front)
        | RequestType::AddHttpsFrontendWithPriority(front)
        | RequestType::AddHttpsFrontendWithExtendedRedirect(front)
        | RequestType::AddHttpsFrontendWithHeaderPredicates(front)
        | RequestType::AddHttpsFrontendWithWeightedClusters(front) => {
            Some((ListenerType::Https, front))
        }
        _ => None,
    }
}
