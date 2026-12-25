//! Docker helpers shared by the tool sandbox: container removal, orphan
//! cleanup, exit classification and workspace permissions.

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agents_core::RunId;
use agents_core::sandbox::{SandboxError, Termination};
use async_trait::async_trait;
use bollard::Docker;
use bollard::query_parameters::{ListContainersOptionsBuilder, RemoveContainerOptionsBuilder};

use crate::error::map_err;
use crate::spec::{
    LABEL_AGENT, LABEL_AGENT_KEY, LABEL_INSTANCE, LABEL_MANAGED, LABEL_RUN, LABEL_TENANT,
};

/// What the cleanup needs to know about one container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ContainerInfo {
    pub id: String,
    pub labels: HashMap<String, String>,
    /// Creation time, seconds since the Unix epoch (`None` if unknown).
    pub created: Option<i64>,
}

/// The part of the engine API the cleanup uses; a seam for tests.
#[async_trait]
pub(crate) trait Engine: Send + Sync {
    /// Containers in any state carrying every `labels` pair.
    async fn list_labelled(
        &self,
        labels: &[(&str, String)],
    ) -> Result<Vec<ContainerInfo>, SandboxError>;
    /// Force-remove a container; a missing container is not an error.
    async fn remove(&self, id: &str) -> Result<(), SandboxError>;
}

#[async_trait]
impl Engine for Docker {
    async fn list_labelled(
        &self,
        labels: &[(&str, String)],
    ) -> Result<Vec<ContainerInfo>, SandboxError> {
        let filters = HashMap::from([(
            "label",
            labels
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>(),
        )]);
        let options = ListContainersOptionsBuilder::default()
            .all(true)
            .filters(&filters)
            .build();
        let containers = self
            .list_containers(Some(options))
            .await
            .map_err(|e| map_err("list containers", e))?;
        Ok(containers
            .into_iter()
            .filter_map(|c| {
                Some(ContainerInfo {
                    id: c.id?,
                    labels: c.labels.unwrap_or_default(),
                    created: c.created,
                })
            })
            .collect())
    }

    async fn remove(&self, id: &str) -> Result<(), SandboxError> {
        remove_container(self, id).await
    }
}

/// Whether `container` carries every `labels` pair. Re-checked on the
/// client side so that a filter the engine ignored never widens a cleanup.
fn has_labels(container: &ContainerInfo, labels: &[(&str, String)]) -> bool {
    labels
        .iter()
        .all(|(k, v)| container.labels.get(*k).is_some_and(|l| l == v))
}

/// The labels every container of `instance` carries.
pub(crate) fn instance_selector(instance: &str) -> Vec<(&'static str, String)> {
    vec![
        (LABEL_MANAGED, "true".to_owned()),
        (LABEL_INSTANCE, instance.to_owned()),
    ]
}

/// Selects the containers of `instance` belonging to `tenant`.
pub(crate) fn tenant_selector(
    instance: &str,
    tenant: agents_core::TenantId,
) -> Vec<(&'static str, String)> {
    let mut labels = instance_selector(instance);
    labels.push((LABEL_TENANT, tenant.to_string()));
    labels
}

/// Selects the containers of `instance` belonging to `tenant`'s agent `key`.
pub(crate) fn agent_selector(
    instance: &str,
    tenant: agents_core::TenantId,
    key: agents_core::AgentKey,
) -> Vec<(&'static str, String)> {
    let mut labels = tenant_selector(instance, tenant);
    labels.push((LABEL_AGENT_KEY, key.to_string()));
    labels
}

/// Selects the containers of `instance` of run `run_id`.
pub(crate) fn run_selector(instance: &str, run_id: RunId) -> Vec<(&'static str, String)> {
    let mut labels = instance_selector(instance);
    labels.push((LABEL_RUN, run_id.to_string()));
    labels
}

/// Remove `containers`, logging each; returns how many were removed.
async fn remove_all(engine: &dyn Engine, containers: Vec<ContainerInfo>, why: &str) -> usize {
    let mut removed = 0;
    for c in containers {
        let agent = c.labels.get(LABEL_AGENT);
        let run = c.labels.get(LABEL_RUN);
        match engine.remove(&c.id).await {
            Ok(()) => {
                tracing::info!(container = %c.id, agent = ?agent, run = ?run, "removed run container: {why}");
                removed += 1;
            }
            Err(e) => {
                tracing::warn!(container = %c.id, error = %e, "failed to remove run container: {why}")
            }
        }
    }
    removed
}

/// Remove every container (any state) carrying all `labels`. Returns how
/// many were removed.
pub(crate) async fn remove_labelled(
    engine: &dyn Engine,
    labels: &[(&str, String)],
    why: &str,
) -> Result<usize, SandboxError> {
    let containers: Vec<ContainerInfo> = engine
        .list_labelled(labels)
        .await?
        .into_iter()
        .filter(|c| has_labels(c, labels))
        .collect();
    Ok(remove_all(engine, containers, why).await)
}

/// Remove every container (any state) labelled as managed by `instance`.
/// Returns how many were removed.
pub(crate) async fn remove_instance_containers(
    engine: &dyn Engine,
    instance: &str,
) -> Result<usize, SandboxError> {
    remove_labelled(engine, &instance_selector(instance), "orphaned").await
}

/// Seconds since the Unix epoch.
pub(crate) fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// Which of `containers` the periodic sweep removes: managed by `instance`,
/// not of an active run, and created at least `min_age` before `now` (unix
/// seconds). A container without a parseable run id cannot belong to an
/// active run; one without a creation time is kept.
pub(crate) fn sweep_candidates(
    containers: Vec<ContainerInfo>,
    instance: &str,
    is_active: &(dyn Fn(RunId) -> bool + Send + Sync),
    now: i64,
    min_age: Duration,
) -> Vec<ContainerInfo> {
    let min_age = i64::try_from(min_age.as_secs()).unwrap_or(i64::MAX);
    let ours = instance_selector(instance);
    containers
        .into_iter()
        .filter(|c| has_labels(c, &ours))
        .filter(|c| {
            c.created
                .is_some_and(|created| now.saturating_sub(created) >= min_age)
        })
        .filter(|c| {
            let run = c
                .labels
                .get(LABEL_RUN)
                .and_then(|r| uuid::Uuid::parse_str(r).ok())
                .map(RunId);
            !run.is_some_and(is_active)
        })
        .collect()
}

/// One tick of the periodic orphan sweep; see [`sweep_candidates`]. The
/// active runs are consulted after listing, so a run that started its
/// container before the listing is always seen as active.
pub(crate) async fn sweep_orphans(
    engine: &dyn Engine,
    instance: &str,
    is_active: &(dyn Fn(RunId) -> bool + Send + Sync),
    min_age: Duration,
) -> Result<usize, SandboxError> {
    let containers = engine.list_labelled(&instance_selector(instance)).await?;
    let stale = sweep_candidates(containers, instance, is_active, unix_now(), min_age);
    Ok(remove_all(engine, stale, "not part of an active run").await)
}

pub(crate) async fn remove_container(docker: &Docker, name: &str) -> Result<(), SandboxError> {
    let options = RemoveContainerOptionsBuilder::default().force(true).build();
    match docker.remove_container(name, Some(options)).await {
        Ok(())
        | Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        }) => Ok(()),
        Err(e) => Err(map_err("remove container", e)),
    }
}

/// Removes the container in the background if the owning future is dropped (e.g.
/// the caller's future was cancelled) before it could clean up itself.
pub(crate) struct RemoveOnDrop {
    docker: Option<Docker>,
    name: String,
}

impl RemoveOnDrop {
    pub(crate) fn new(docker: Docker, name: String) -> Self {
        Self {
            docker: Some(docker),
            name,
        }
    }

    pub(crate) fn disarm(mut self) {
        self.docker = None;
    }
}

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let Some(docker) = self.docker.take() else {
            return;
        };
        let name = std::mem::take(&mut self.name);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if let Err(e) = remove_container(&docker, &name).await {
                    tracing::warn!(container = %name, error = %e, "failed to remove abandoned container");
                }
            });
        }
    }
}

/// Exit code of a process killed by SIGKILL (128 + 9).
pub(crate) const SIGKILL_EXIT: i64 = 137;
pub(crate) const OOM_RECHECKS: usize = 10;
pub(crate) const OOM_RECHECK_DELAY: Duration = Duration::from_millis(100);

/// Map how a container ended to a [`Termination`]: an exit is a resource
/// limit termination only when the engine reports an OOM kill. Platform
/// initiated stops (timeout, cancellation) keep their classification.
pub(crate) fn classify_exit(termination: Termination, oom_killed: Option<bool>) -> Termination {
    match termination {
        Termination::Exited if oom_killed == Some(true) => Termination::ResourceLimit,
        t => t,
    }
}

#[cfg(test)]
mod cleanup_tests {
    use std::collections::HashSet;
    use std::sync::Mutex;

    use agents_core::{AgentId, AgentKey, TenantId};

    use super::*;

    /// In-memory engine. Ignores label filters when `ignore_filters` is set,
    /// to prove the client-side re-check alone keeps cleanups scoped.
    #[derive(Default)]
    struct FakeEngine {
        containers: Mutex<Vec<ContainerInfo>>,
        ignore_filters: bool,
    }

    impl FakeEngine {
        fn add(&self, id: &str, labels: &[(&str, String)], created: Option<i64>) {
            self.containers.lock().unwrap().push(ContainerInfo {
                id: id.to_owned(),
                labels: labels
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), v.clone()))
                    .collect(),
                created,
            });
        }

        fn ids(&self) -> HashSet<String> {
            let c = self.containers.lock().unwrap();
            c.iter().map(|c| c.id.clone()).collect()
        }
    }

    #[async_trait]
    impl Engine for FakeEngine {
        async fn list_labelled(
            &self,
            labels: &[(&str, String)],
        ) -> Result<Vec<ContainerInfo>, SandboxError> {
            let c = self.containers.lock().unwrap();
            Ok(c.iter()
                .filter(|c| self.ignore_filters || has_labels(c, labels))
                .cloned()
                .collect())
        }

        async fn remove(&self, id: &str) -> Result<(), SandboxError> {
            self.containers.lock().unwrap().retain(|c| c.id != id);
            Ok(())
        }
    }

    fn container_labels(
        instance: &str,
        tenant: TenantId,
        slug: &str,
        run: RunId,
    ) -> Vec<(&'static str, String)> {
        let slug = AgentId::new(slug).unwrap();
        let mut l = agent_selector(instance, tenant, AgentKey::derive(tenant, &slug));
        l.push((LABEL_AGENT, slug.to_string()));
        l.push((LABEL_RUN, run.to_string()));
        l
    }

    const MIN_AGE: Duration = Duration::from_secs(120);

    fn engines() -> [FakeEngine; 2] {
        [
            FakeEngine::default(),
            FakeEngine {
                ignore_filters: true,
                ..Default::default()
            },
        ]
    }

    #[tokio::test]
    async fn sweep_keeps_active_foreign_and_fresh_containers() {
        for engine in engines() {
            let t = TenantId::random();
            let old = unix_now() - 600;
            let (active, stale, foreign, fresh) =
                (RunId::new(), RunId::new(), RunId::new(), RunId::new());
            engine.add("active", &container_labels("me", t, "a", active), Some(old));
            engine.add("stale", &container_labels("me", t, "a", stale), Some(old));
            engine.add(
                "foreign",
                &container_labels("other", t, "a", foreign),
                Some(old),
            );
            engine.add(
                "fresh",
                &container_labels("me", t, "a", fresh),
                Some(unix_now()),
            );
            engine.add("no-created", &container_labels("me", t, "a", stale), None);
            let mut unmanaged = container_labels("me", t, "a", stale);
            unmanaged.retain(|(k, _)| *k != LABEL_MANAGED);
            engine.add("unmanaged", &unmanaged, Some(old));

            let is_active = move |r: RunId| r == active;
            let n = sweep_orphans(&engine, "me", &is_active, MIN_AGE)
                .await
                .unwrap();
            assert_eq!(n, 1);
            assert_eq!(
                engine.ids(),
                ["active", "foreign", "fresh", "no-created", "unmanaged"]
                    .map(str::to_owned)
                    .into()
            );
        }
    }

    #[test]
    fn sweep_age_threshold_is_inclusive_and_injectable() {
        let t = TenantId::random();
        let run = RunId::new();
        let c = |created| ContainerInfo {
            id: "c".into(),
            labels: container_labels("me", t, "a", run)
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v))
                .collect(),
            created: Some(created),
        };
        let none = |_| false;
        assert_eq!(
            sweep_candidates(vec![c(880)], "me", &none, 1000, MIN_AGE).len(),
            1
        );
        assert_eq!(
            sweep_candidates(vec![c(881)], "me", &none, 1000, MIN_AGE).len(),
            0
        );
        assert_eq!(
            sweep_candidates(vec![c(1000)], "me", &none, 1000, Duration::ZERO).len(),
            1
        );
    }

    #[test]
    fn container_without_run_id_is_an_orphan() {
        let c = ContainerInfo {
            id: "c".into(),
            labels: instance_selector("me")
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v))
                .collect(),
            created: Some(0),
        };
        let all = |_| true;
        assert_eq!(
            sweep_candidates(vec![c], "me", &all, 1000, MIN_AGE).len(),
            1
        );
    }

    #[tokio::test]
    async fn deletion_cleanup_selects_by_tenant_and_agent_key_not_slug() {
        for engine in engines() {
            let (a, b) = (TenantId::random(), TenantId::random());
            engine.add(
                "a-writer",
                &container_labels("me", a, "writer", RunId::new()),
                Some(0),
            );
            engine.add(
                "a-other",
                &container_labels("me", a, "other", RunId::new()),
                Some(0),
            );
            engine.add(
                "b-writer",
                &container_labels("me", b, "writer", RunId::new()),
                Some(0),
            );
            engine.add(
                "a-writer-elsewhere",
                &container_labels("other", a, "writer", RunId::new()),
                Some(0),
            );

            let key = AgentKey::derive(a, &AgentId::new("writer").unwrap());
            let n = remove_labelled(&engine, &agent_selector("me", a, key), "test")
                .await
                .unwrap();
            assert_eq!(n, 1);
            assert_eq!(
                engine.ids(),
                ["a-other", "b-writer", "a-writer-elsewhere"]
                    .map(str::to_owned)
                    .into()
            );

            let n = remove_labelled(&engine, &tenant_selector("me", a), "test")
                .await
                .unwrap();
            assert_eq!(n, 1);
            assert_eq!(
                engine.ids(),
                ["b-writer", "a-writer-elsewhere"].map(str::to_owned).into()
            );
        }
    }

    #[tokio::test]
    async fn run_cleanup_selects_by_run_id() {
        for engine in engines() {
            let t = TenantId::random();
            let (r1, r2) = (RunId::new(), RunId::new());
            engine.add("r1", &container_labels("me", t, "a", r1), Some(0));
            engine.add("r2", &container_labels("me", t, "a", r2), Some(0));
            engine.add(
                "r1-elsewhere",
                &container_labels("other", t, "a", r1),
                Some(0),
            );
            let n = remove_labelled(&engine, &run_selector("me", r1), "test")
                .await
                .unwrap();
            assert_eq!(n, 1);
            assert_eq!(
                engine.ids(),
                ["r2", "r1-elsewhere"].map(str::to_owned).into()
            );
        }
    }
}

#[cfg(test)]
mod classify_tests {
    use super::*;

    #[test]
    fn only_engine_reported_oom_means_resource_limit() {
        use Termination::*;
        assert_eq!(classify_exit(Exited, Some(true)), ResourceLimit);
        assert_eq!(classify_exit(Exited, Some(false)), Exited);
        assert_eq!(classify_exit(Exited, None), Exited);
        assert_eq!(classify_exit(TimedOut, Some(true)), TimedOut);
        assert_eq!(classify_exit(Cancelled, Some(true)), Cancelled);
    }
}
