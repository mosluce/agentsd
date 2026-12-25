//! The platform's bridge network for tool containers that are granted egress.

use std::collections::HashMap;
use std::net::IpAddr;

use agents_core::sandbox::SandboxError;
use bollard::Docker;
use bollard::models::{NetworkCreateRequest, NetworkInspect as Network};

use crate::error::map_err;
use crate::spec::{LABEL_INSTANCE, LABEL_MANAGED};

/// Docker bridge option that blocks traffic between containers on the
/// network. Run containers of different agents must not reach each other;
/// traffic to the internet is unaffected.
pub const ICC_OPTION: &str = "com.docker.network.bridge.enable_icc";
/// Docker bridge option naming the host interface of the bridge. The
/// platform sets it to the network's name (see [`bridge_interface`]) so the
/// host firewall (`scripts/egress-firewall.sh`) can target the interface
/// before the network exists and after it is recreated.
pub const BRIDGE_NAME_OPTION: &str = "com.docker.network.bridge.name";
/// Longest Linux interface name (`IFNAMSIZ` - 1).
const MAX_INTERFACE_LEN: usize = 15;

/// The host interface name the platform gives the bridge of `network`: the
/// network name itself when it is a valid interface name (at most 15
/// characters of `[A-Za-z0-9_.-]`, e.g. the default `agents-net`). Longer
/// names get Docker's default `br-<network id prefix>`, which the firewall
/// script resolves with `docker network inspect`.
pub fn bridge_interface(network: &str) -> Option<&str> {
    let valid = !network.is_empty()
        && network.len() <= MAX_INTERFACE_LEN
        && network != "."
        && network != ".."
        && network
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    valid.then_some(network)
}

/// What [`ensure_network`] found or created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NetworkInfo {
    /// The network's ID: an egress decision covers this network only.
    pub id: Option<String>,
    /// The bridge's gateway address (a host address).
    pub gateway: Option<IpAddr>,
    /// Whether the network was created (or recreated) by this call.
    pub created: bool,
}

fn option<'a>(network: &'a Network, key: &str) -> Option<&'a str> {
    network
        .options
        .as_ref()
        .and_then(|o| o.get(key))
        .map(String::as_str)
}

fn gateway(network: &Network) -> Option<IpAddr> {
    network
        .ipam
        .as_ref()?
        .config
        .as_ref()?
        .iter()
        .filter_map(|c| c.gateway.as_deref()?.parse::<IpAddr>().ok())
        .find(IpAddr::is_ipv4)
}

/// Why an existing network must be recreated, if it must.
pub(crate) fn needs_recreate(network: &Network, name: &str) -> Option<String> {
    if option(network, ICC_OPTION) != Some("false") {
        return Some(format!("allows traffic between containers ({ICC_OPTION})"));
    }
    if let Some(iface) = bridge_interface(name)
        && option(network, BRIDGE_NAME_OPTION) != Some(iface)
    {
        return Some(format!(
            "its bridge interface is not named {iface} ({BRIDGE_NAME_OPTION})"
        ));
    }
    None
}

/// Create the bridge network (with inter-container traffic disabled and the
/// interface name of [`bridge_interface`]) if it does not exist yet. An
/// existing network with other settings is recreated when nothing is
/// attached to it; otherwise an existing network that still allows
/// inter-container traffic is an error (agent isolation would be weakened),
/// and one with Docker's default interface name is kept with a warning (the
/// firewall script resolves that name too).
pub(crate) async fn ensure_network(
    docker: &Docker,
    name: &str,
    instance: &str,
) -> Result<NetworkInfo, SandboxError> {
    if let Ok(existing) = docker.inspect_network(name, None).await {
        let Some(problem) = needs_recreate(&existing, name) else {
            return Ok(NetworkInfo {
                id: existing.id.clone(),
                gateway: gateway(&existing),
                created: false,
            });
        };
        let in_use = existing.containers.as_ref().is_some_and(|c| !c.is_empty());
        if in_use {
            if option(&existing, ICC_OPTION) != Some("false") {
                return Err(SandboxError::Other(format!(
                    "network {name} allows traffic between containers; stop the containers \
                     attached to it and remove it (`docker network rm {name}`) so the platform \
                     can recreate it with {ICC_OPTION}=false"
                )));
            }
            tracing::warn!(
                network = name,
                "network {name} {problem}; it is in use, so it is kept. Remove it while no run \
                 is active (`docker network rm {name}`) to let the platform recreate it"
            );
            return Ok(NetworkInfo {
                id: existing.id.clone(),
                gateway: gateway(&existing),
                created: false,
            });
        }
        tracing::info!(network = name, "recreating network {name}: {problem}");
        docker
            .remove_network(name)
            .await
            .map_err(|e| map_err("remove network with outdated settings", e))?;
    }
    let mut options = HashMap::from([(ICC_OPTION.to_owned(), "false".to_owned())]);
    if let Some(iface) = bridge_interface(name) {
        options.insert(BRIDGE_NAME_OPTION.to_owned(), iface.to_owned());
    }
    let request = NetworkCreateRequest {
        name: name.to_owned(),
        driver: Some("bridge".to_owned()),
        options: Some(options),
        labels: Some(HashMap::from([
            (LABEL_MANAGED.to_owned(), "true".to_owned()),
            (LABEL_INSTANCE.to_owned(), instance.to_owned()),
        ])),
        ..Default::default()
    };
    let created = match docker.create_network(request).await {
        Ok(_) => true,
        // Created concurrently by someone else.
        Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 409, ..
        }) => false,
        Err(e) => return Err(map_err("create network", e)),
    };
    let network = docker
        .inspect_network(name, None)
        .await
        .map_err(|e| map_err("inspect network", e))?;
    Ok(NetworkInfo {
        id: network.id.clone(),
        gateway: gateway(&network),
        created,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bollard::models::{Ipam, IpamConfig};

    #[test]
    fn interface_is_the_network_name_when_valid() {
        assert_eq!(bridge_interface("agents-net"), Some("agents-net"));
        assert_eq!(bridge_interface("a.b_c-15chars12"), Some("a.b_c-15chars12"));
        assert_eq!(bridge_interface("sixteen-chars-xx"), None);
        assert_eq!(bridge_interface(""), None);
        assert_eq!(bridge_interface(".."), None);
        assert_eq!(bridge_interface("has space"), None);
        assert_eq!(bridge_interface("slash/x"), None);
    }

    fn net(options: &[(&str, &str)]) -> Network {
        Network {
            options: Some(
                options
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                    .collect(),
            ),
            ipam: Some(Ipam {
                config: Some(vec![
                    IpamConfig {
                        gateway: Some("fd00::1".to_owned()),
                        ..Default::default()
                    },
                    IpamConfig {
                        gateway: Some("172.20.0.1".to_owned()),
                        ..Default::default()
                    },
                ]),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn recreate_when_icc_or_interface_name_differ() {
        let good = net(&[(ICC_OPTION, "false"), (BRIDGE_NAME_OPTION, "agents-net")]);
        assert_eq!(needs_recreate(&good, "agents-net"), None);
        assert!(needs_recreate(&net(&[(ICC_OPTION, "true")]), "agents-net").is_some());
        assert!(needs_recreate(&net(&[(ICC_OPTION, "false")]), "agents-net").is_some());
        // A long name keeps Docker's default interface name.
        assert_eq!(
            needs_recreate(&net(&[(ICC_OPTION, "false")]), "agents-very-long-name"),
            None
        );
        assert_eq!(gateway(&good), Some("172.20.0.1".parse().unwrap()));
    }
}
