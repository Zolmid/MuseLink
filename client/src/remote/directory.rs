//! The change cursor belongs to the daemon. A group_id bookmark only selects
//! a page for a caller and must never alter the daemon's subscriptions.
use super::*;
use crate::inbox::{DirectoryUpdate, Membership};
use muselink_auth::directory::{DIRECTORY_PAGE_SIZE, ListPage};
use serde::Deserialize;
use std::collections::HashSet;

struct Listing<'a> {
    request: &'a Value,
    page: ListPage<'a>,
}

impl Remote {
    pub(super) async fn list_groups(&self, data: &Value) -> Value {
        let Some(page) = ListPage::parse(data) else {
            return error("invalid_page", Msg::GroupPage.text());
        };
        self.sync_directory(Some(Listing {
            request: data,
            page,
        }))
        .await
        .unwrap_or_else(|_| error("offline", Msg::SyncFailed.text()))
    }

    pub(super) async fn sync(&self) -> Result<()> {
        self.sync_directory(None).await.map(drop)
    }

    async fn sync_directory(&self, listing: Option<Listing<'_>>) -> Result<Value> {
        let mut recovery = self.recovery.lock().await;
        let result = self
            .receive_directory(&mut recovery, listing.as_ref())
            .await;
        if result.is_ok() {
            recovery.clear();
        } else {
            // A fresh signed reconciliation is required after loss of contact.
            // The received pages survive this suspension, including a restart.
            self.suspend().await;
        }
        result
    }

    async fn receive_directory(
        &self,
        recovery: &mut RecoveryHeads,
        listing: Option<&Listing<'_>>,
    ) -> Result<Value> {
        let revision = self.routes.read().await.revision;
        let personal = self.db.personal_cursor().await?;
        let mut cursor = self.db.directory_cursor().await?;
        let mut reset = false;
        loop {
            let mut request = json!({
                "op":"sync","after":personal.unwrap_or(0),
                "directory_after":cursor.0,"client_version":env!("CARGO_PKG_VERSION")
            });
            if cursor.1 != 0 {
                request["directory_base"] = json!(cursor.1);
            }
            if listing.is_none() {
                // During a Worker rollback, older servers still recognize this.
                request["compact"] = json!(true);
            }
            let mut page = self.send(&request).await?;
            ensure!(page["op"] == "sync", "directory unavailable");
            let legacy = !page
                .as_object()
                .context("invalid directory")?
                .keys()
                .any(|k| k.starts_with("directory_") || k == "removed");
            if !legacy && page["directory_reset"] == true {
                ensure!(
                    !reset && cursor.0 > 0 && page["directory_after"] == cursor.0,
                    "invalid directory reset"
                );
                self.db.reset_directory().await?;
                recovery.clear();
                cursor = (0, 0);
                reset = true;
                continue;
            }
            let next = if legacy {
                None
            } else {
                validate_page(&page, cursor)?
            };
            let groups = Vec::<Membership>::deserialize(&page["groups"])?;
            let mut epochs = HashMap::with_capacity(groups.len());
            for group in &groups {
                ensure!(
                    valid_group(&group.group_id)
                        && !group.epoch.is_empty()
                        && epochs
                            .insert(group.group_id.clone(), group.epoch.clone())
                            .is_none(),
                    "invalid or duplicate membership"
                );
            }
            let heads = if personal.is_none() {
                // A retry can move a previously read group to a later page.
                // Only a full legacy snapshot proves that an absent ID left.
                recovery.retain(|id, (epoch, _)| epochs.get(id).map_or(!legacy, |e| e == epoch));
                if let Some(removed) = page["removed"].as_array() {
                    for id in removed.iter().filter_map(Value::as_str) {
                        recovery.remove(id);
                    }
                }
                self.recover_heads(recovery, &groups).await?
            } else {
                HashMap::new()
            };
            let routes = self.routes.read().await;
            ensure!(routes.revision == revision, "directory invalidated");
            if let Some(continuation) = next {
                self.db.stage_directory(page, heads).await?;
                cursor = continuation;
                // Staging persisted these heads. Keep any that moved out of this page.
                for id in epochs.keys() {
                    recovery.remove(id);
                }
                continue;
            }
            drop(routes);
            let more = page["more"].as_bool().context("missing event marker")?;
            ensure!(
                !more
                    || page["events"]
                        .as_array()
                        .is_some_and(|rows| !rows.is_empty()),
                "empty event page"
            );
            let muse = page["muse_id"].clone();
            let version = page["server_version"].clone();
            let mut legacy_groups = None;
            if legacy {
                let snapshot = Snapshot::deserialize(&page)?;
                if listing.is_some() {
                    legacy_groups = Some(page["groups"].take());
                }
                self.install(revision, snapshot, heads, epochs).await?;
            } else {
                let mut routes = self.routes.write().await;
                ensure!(routes.revision == revision, "directory invalidated");
                let update = self
                    .db
                    .commit_directory(page, heads, routes.active.is_none())
                    .await?;
                self.apply_routes(&mut routes, update);
            }
            if more {
                self.refresh.notify_one();
            }
            let Some(list) = listing else {
                return Ok(Value::Null);
            };
            let _guard = self
                .delivery_guard()
                .await
                .context("directory invalidated")?;
            let mut result = if let Some(groups) = legacy_groups {
                self.legacy_listing(groups, list).await?
            } else {
                self.db
                    .directory_page(
                        list.request.clone(),
                        list.page.after.to_owned(),
                        list.page.limit,
                    )
                    .await?
            };
            result["op"] = list.request["op"].clone();
            result["muse_id"] = muse;
            result["server_version"] = version;
            result["client_version"] = json!(env!("CARGO_PKG_VERSION"));
            if list.request["op"] == "sync" {
                result["after"] = json!(self.db.personal_cursor().await?);
                result["more"] = json!(more);
            }
            return Ok(result);
        }
    }

    async fn legacy_listing(&self, mut groups: Value, listing: &Listing<'_>) -> Result<Value> {
        let items = groups.as_array_mut().context("missing groups")?;
        if listing.request["op"] == "groups" {
            Selector::parse(listing.request)
                .context("invalid selector")?
                .filter_memberships(items);
        }
        items.retain(|g| {
            g["group_id"]
                .as_str()
                .is_some_and(|id| id > listing.page.after)
        });
        let next = (items.len() > listing.page.limit)
            .then(|| items[listing.page.limit - 1]["group_id"].clone());
        items.truncate(listing.page.limit);
        self.db
            .group_counts(json!({"groups":groups,"next_after_group_id":next}))
            .await
    }

    async fn recover_heads(
        &self,
        recovery: &mut RecoveryHeads,
        groups: &[Membership],
    ) -> Result<HashMap<String, i64>> {
        let mut heads = HashMap::new();
        for item in groups {
            let id = &item.group_id;
            if item.epoch == "legacy" && self.db.has_legacy_cursor(id).await? {
                continue;
            }
            if let Some((_, seq)) = recovery.get(id)
                && *seq >= item.live_after
            {
                heads.insert(id.clone(), *seq);
                continue;
            }
            let head = self.send(&json!({"op":"head","group_id":id})).await?;
            ensure!(
                head["op"] == "head" && head["group_id"] == *id && head["epoch"] == item.epoch,
                "membership changed during recovery"
            );
            let seq = head["seq"].as_i64().context("invalid recovery head")?;
            ensure!(seq >= item.live_after, "invalid recovery cursor");
            recovery.insert(id.clone(), (item.epoch.clone(), seq));
            heads.insert(id.clone(), seq);
        }
        Ok(heads)
    }

    pub(super) async fn install(
        &self,
        revision: u64,
        snapshot: Snapshot,
        heads: HashMap<String, i64>,
        directory: HashMap<String, String>,
    ) -> Result<()> {
        let mut routes = self.routes.write().await;
        ensure!(routes.revision == revision, "directory invalidated");
        let changed_windows = self.db.reconcile(snapshot, heads).await?;
        self.apply_routes(
            &mut routes,
            DirectoryUpdate {
                changed_windows,
                routes: directory,
                replace: true,
                removed: vec![],
            },
        );
        Ok(())
    }

    fn apply_routes(&self, routes: &mut Directory, update: DirectoryUpdate) {
        let active = routes.active.get_or_insert_with(HashMap::new);
        if update.replace {
            active.retain(|id, _| update.routes.contains_key(id));
        }
        for id in update.removed {
            active.remove(&id);
        }
        for (group, epoch) in update.routes {
            if active
                .get(&group)
                .is_some_and(|s| s.epoch == epoch && !s.task.is_finished())
            {
                continue;
            }
            active.remove(&group);
            active.insert(group.clone(), chat::subscribe(self, group, epoch));
        }
        for group in update.changed_windows {
            if let Some(subscription) = active.get(&group) {
                subscription.mailbox.wake.notify_one();
            }
        }
    }
}

fn validate_page(page: &Value, cursor: (i64, i64)) -> Result<Option<(i64, i64)>> {
    let number = |key: &str| {
        page[key]
            .as_i64()
            .filter(|v| (0..=9_007_199_254_740_991).contains(v))
            .context("invalid directory cursor")
    };
    let next = number("directory_next")?;
    let base = number("directory_base")?;
    let more = page["directory_more"]
        .as_bool()
        .context("invalid directory continuation")?;
    let groups = page["groups"].as_array().context("missing groups")?;
    let removed = page["removed"].as_array().context("missing removals")?;
    ensure!(
        number("directory_after")? == cursor.0
            && next >= cursor.0
            && (cursor.0 == 0 || base == cursor.1)
            && (next > cursor.0 || (!more && groups.is_empty() && removed.is_empty()))
            && groups.len() + removed.len() <= DIRECTORY_PAGE_SIZE,
        "invalid directory progress"
    );
    let mut ids = HashSet::new();
    for id in groups.iter().map(|g| &g["group_id"]).chain(removed) {
        let id = id
            .as_str()
            .filter(|s| valid_group(s))
            .context("invalid group ID")?;
        ensure!(ids.insert(id), "duplicate directory change");
    }
    if more {
        ensure!(
            !ids.is_empty() && page.get("events").is_none(),
            "invalid partial directory"
        );
    } else {
        ensure!(
            page["pending_action_ids"].is_array() && page["events"].is_array(),
            "incomplete directory"
        );
    }
    Ok(more.then_some((next, base)))
}
