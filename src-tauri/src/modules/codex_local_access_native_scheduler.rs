// Soft scheduling state is independent of durable upstream ownership.
type NativeAccountRank = (std::cmp::Reverse<AccountUsagePriority>, usize, (i64, i64, i64));

/// Smooth weighted round-robin state. The state is kept per routing namespace
/// so different callers, models and account scopes do not consume each other's
/// scheduling credits.
#[derive(Default)]
struct WeightedRoutingState {
    current: HashMap<String, i64>,
    weights: HashMap<String, u32>,
}

fn native_account_routing_rule<'a>(
    account: &CodexAccount,
    collection: &'a CodexLocalAccessCollection,
) -> Option<&'a CodexLocalAccessCustomRoutingRule> {
    collection
        .custom_routing_rules
        .iter()
        .find(|rule| rule.account_id == account.id)
}

fn native_account_rank(
    account: &CodexAccount,
    collection: &CodexLocalAccessCollection,
    key: Option<&CodexLocalAccessApiKey>,
    now: i64,
) -> NativeAccountRank {
    native_member_rank(&account.id, collection, key, NativeMemberMetrics {
        plan: resolve_plan_rank(account),
        quota: resolve_remaining_quota(account),
        expiry: resolve_subscription_expiry_ms(account),
        reset: resolve_five_hour_reset_at(account, now),
        weekly_reset: resolve_weekly_reset_at(account, now),
    })
}

#[derive(Default, Clone, Copy)]
struct NativeMemberMetrics {
    plan: Option<i32>,
    quota: Option<i32>,
    expiry: Option<i64>,
    reset: Option<i64>,
    weekly_reset: Option<i64>,
}

fn native_member_rank(
    id: &str,
    collection: &CodexLocalAccessCollection,
    key: Option<&CodexLocalAccessApiKey>,
    metrics: NativeMemberMetrics,
) -> NativeAccountRank {
    use CodexLocalAccessRoutingStrategy as Strategy;
    let NativeMemberMetrics { plan, quota, expiry, reset, weekly_reset } = metrics;
    // Round-robin modes intentionally ignore plan and API-key pin ordering.
    // Eligibility and cooldown filtering still happen before this function is
    // called, so every item here is a usable member for this request.
    let round_robin = matches!(
        collection.routing_strategy,
        Strategy::RoundRobin | Strategy::WeightedRoundRobin
    );
    let pinned = if round_robin {
        usize::MAX
    } else {
        key.and_then(|k| k.priority_account_ids.iter().position(|v| v == id))
            .unwrap_or(usize::MAX)
    };
    let rule = collection.custom_routing_rules.iter().find(|rule| rule.account_id == id);
    let high_plan = -i64::from(plan.unwrap_or(-1));
    let high_quota = -i64::from(quota.unwrap_or(-1));
    let order = match collection.routing_strategy {
        Strategy::QuotaHighFirst => (high_quota, high_plan, 0),
        Strategy::QuotaLowFirst => (i64::from(quota.unwrap_or(i32::MAX)), high_plan, 0),
        Strategy::PlanLowFirst => (i64::from(plan.unwrap_or(i32::MAX)), high_quota, 0),
        Strategy::ExpirySoonFirst => (
            expiry.unwrap_or(i64::MAX),
            high_plan,
            high_quota,
        ),
        Strategy::WeeklyResetSoonFirst => (weekly_reset.unwrap_or(i64::MAX), high_plan, high_quota),
        Strategy::FiveHourResetSoonFirst => (
            reset.unwrap_or(i64::MAX),
            high_plan,
            high_quota,
        ),
        Strategy::Custom => (
            -(rule.map(|rule| i64::from(rule.priority)).unwrap_or(0)),
            0,
            0,
        ),
        // CLIProxyAPI narrows candidates to the highest configured priority
        // before applying either rotation policy.
        Strategy::RoundRobin | Strategy::WeightedRoundRobin => (
            -(rule.map(|rule| i64::from(rule.priority)).unwrap_or(0)),
            0,
            0,
        ),
        Strategy::PriorityFill => (
            -(rule.map(|rule| i64::from(rule.priority)).unwrap_or(0)),
            0,
            0,
        ),
        Strategy::Random => (0, 0, 0),
        _ => (high_plan, high_quota, 0),
    };
    (std::cmp::Reverse(account_usage_priority(rule)), pinned, order)
}

fn native_routing_namespace(
    caller: &native_contract::Caller,
    model: &str,
    scope: &[String],
    target: Option<&str>,
) -> String {
    let mut scope = scope.to_vec();
    scope.sort();
    scope.dedup();
    // JSON keeps user-controlled separators unambiguous. Requested model
    // namespaces remain distinct even when they resolve to the same upstream.
    serde_json::to_string(&(caller.id.as_str(), model, scope, target)).unwrap_or_default()
}

fn native_sort_accounts_scoped(
    host: &NativeHostBridge,
    accounts: &mut [CodexAccount],
    collection: &CodexLocalAccessCollection,
    key: Option<&CodexLocalAccessApiKey>,
    namespace: &str,
) {
    let now = chrono::Utc::now().timestamp();
    native_sort_ranked(host, accounts, collection, namespace,
        |account| &account.id, |account| native_account_rank(account, collection, key, now));
}

fn native_sort_ranked<T>(
    host: &NativeHostBridge,
    accounts: &mut [T],
    collection: &CodexLocalAccessCollection,
    namespace: &str,
    id: impl Fn(&T) -> &str,
    rank: impl Fn(&T) -> NativeAccountRank,
) {
    use CodexLocalAccessRoutingStrategy as Strategy;
    if accounts.len() < 2 {
        return;
    }
    if collection.routing_strategy == Strategy::Random {
        accounts.shuffle(&mut rand::thread_rng());
    }
    accounts.sort_by_key(&rank);
    if collection.routing_strategy == Strategy::Random {
        return;
    }
    let cursor = host
        .routing_cursors
        .lock()
        .ok()
        .and_then(|cursors| cursors.get(namespace).cloned());
    let first_rank = rank(&accounts[0]);
    let end = accounts
        .iter()
        .take_while(|account| rank(account) == first_rank)
        .count();
    if end < 2 {
        return;
    }
    // Priority-fill deliberately keeps the highest-priority member at the
    // front. Once that member becomes unavailable, the eligible set is rebuilt
    // and the next priority member is promoted.
    if collection.routing_strategy == Strategy::PriorityFill {
        return;
    }
    if collection.routing_strategy == Strategy::RoundRobin {
        // Reserve the turn while holding the cursor lock. This prevents
        // concurrent requests from observing the same last-picked account
        // before the request layer records its completion.
        let mut cursors = host.routing_cursors.lock().unwrap_or_else(|e| e.into_inner());
        if !cursors.contains_key(namespace) && cursors.len() >= NATIVE_ROUTING_CURSOR_LIMIT {
            if let Some(key) = cursors.keys().next().cloned() {
                cursors.remove(&key);
            }
        }
        let cursor = cursors.entry(namespace.to_owned()).or_default();
        let start = if cursor.0.is_empty() {
            0
        } else {
            accounts[..end]
                .iter()
                .position(|account| id(account) == cursor.0)
                .map(|index| (index + 1) % end)
                .unwrap_or(0)
        };
        accounts[..end].rotate_left(start);
        cursor.0 = id(&accounts[0]).to_owned();
        cursor.1 = cursor.1.wrapping_add(1);
        return;
    }
    if collection.routing_strategy == Strategy::WeightedRoundRobin {
        let mut state = host.weighted_routing_states.lock().unwrap_or_else(|e| e.into_inner());
        if !state.contains_key(namespace) && state.len() >= NATIVE_ROUTING_CURSOR_LIMIT {
            if let Some(key) = state.keys().next().cloned() {
                state.remove(&key);
            }
        }
        let entry = state.entry(namespace.to_owned()).or_default();
        let weights: HashMap<String, u32> = accounts[..end]
            .iter()
            .map(|account| {
                let weight = collection
                    .custom_routing_rules
                    .iter()
                    .find(|rule| rule.account_id == id(account))
                    .map_or(1, |rule| rule.weight.max(1));
                (id(account).to_owned(), weight)
            })
            .collect();
        // A real configuration change resets accumulated credits. Temporary
        // exclusions do not, which keeps a cooling account from losing its turn.
        if weights.iter().any(|(account_id, weight)| {
            match entry.weights.get(account_id) {
                Some(old) => old != weight,
                None => true,
            }
        }) {
            entry.current.clear();
        }
        entry.weights.extend(weights.iter().map(|(id, weight)| (id.clone(), *weight)));
        // Permanent account deletion should not leave credits behind forever.
        // An account that is merely cooling remains in the collection and is
        // intentionally retained for the next eligible request.
        entry.weights.retain(|account_id, _| {
            collection.account_ids.iter().any(|configured| configured == account_id)
        });
        let weighted_ids: HashSet<String> = entry.weights.keys().cloned().collect();
        entry.current.retain(|account_id, _| weighted_ids.contains(account_id));
        let total_weight = weights.values().fold(0i64, |sum, weight| {
            sum.saturating_add(i64::from(*weight))
        });
        if total_weight <= 0 {
            return;
        }
        let mut picked_index = 0usize;
        let mut picked_current = i64::MIN;
        for (index, account) in accounts[..end].iter().enumerate() {
            let account_id = id(account).to_owned();
            let weight = i64::from(*weights.get(&account_id).unwrap_or(&1));
            let current = entry.current.entry(account_id).or_insert(0);
            *current = (*current).saturating_add(weight);
            if *current > picked_current {
                picked_current = *current;
                picked_index = index;
            }
        }
        let picked_id = id(&accounts[picked_index]).to_owned();
        if let Some(current) = entry.current.get_mut(&picked_id) {
            *current = (*current).saturating_sub(total_weight);
        }
        accounts[..end].rotate_left(picked_index);
        return;
    }
    if collection.routing_strategy == Strategy::Custom {
        let mut rng = rand::thread_rng();
        let ranks: HashMap<String, f64> = accounts[..end]
            .iter()
            .map(|account| {
                let weight = collection
                    .custom_routing_rules
                    .iter()
                    .find(|rule| rule.account_id == id(account))
                    .map_or(1, |rule| rule.weight.max(1));
                (
                    id(account).to_owned(),
                    -rng.gen_range(f64::MIN_POSITIVE..1.0f64).ln() / f64::from(weight),
                )
            })
            .collect();
        accounts[..end].sort_by(|left, right| ranks[id(left)].total_cmp(&ranks[id(right)]));
        return;
    }
    let start = if let Some((last, _)) = cursor {
        if let Some(index) = accounts[..end]
            .iter()
            .position(|account| id(account) == last)
        {
            (index + 1) % end
        } else {
            // Cooling down a previous member must not reset this caller's turn.
            let previous = collection.account_ids.iter().position(|id| id == &last);
            accounts[..end]
                .iter()
                .position(|account| {
                    previous.is_some_and(|previous| {
                        collection
                            .account_ids
                            .iter()
                            .position(|item| item == id(account))
                            .is_some_and(|index| index > previous)
                    })
                })
                .unwrap_or(0)
        }
    } else {
        0
    };
    accounts[..end].rotate_left(start);
}

fn native_commit_routing_cursor(host: &NativeHostBridge, namespace: &str, account: &str) {
    if let Ok(mut cursors) = host.routing_cursors.lock() {
        if !cursors.contains_key(namespace) && cursors.len() >= NATIVE_ROUTING_CURSOR_LIMIT {
            // This is disposable rotation state, not durable continuity history.
            if let Some(key) = cursors.keys().next().cloned() {
                cursors.remove(&key);
            }
        }
        let cursor = cursors.entry(namespace.to_owned()).or_default();
        cursor.0 = account.to_owned();
        cursor.1 = cursor.1.wrapping_add(1);
    }
}

fn native_soft_binding_key(caller: &str, model: &str, identity: &str) -> String {
    serde_json::to_string(&(caller, model, identity)).unwrap_or_default()
}

// A child may inherit its parent's preference, but owns only its local keys.
// Distinct session/thread aliases without an explicit parent retain their
// ordinary alias behavior; the parent relationship is authoritative here.
fn native_soft_binding_ids<'a>(
    session: Option<&'a str>,
    thread: Option<&'a str>,
    parent: Option<&'a str>,
) -> (Vec<&'a str>, Option<&'a str>) {
    let parent = parent.filter(|parent| {
        thread.is_some_and(|thread| thread != *parent)
            || session.is_some_and(|session| session != *parent)
    });
    // Codex children may retain the root session while naming an immediate
    // parent from another level. An independent child thread is its sole local
    // routing identity; never publish the shared root session as a child alias.
    if let Some(parent) = parent {
        let local = thread
            .filter(|thread| *thread != parent)
            .or_else(|| session.filter(|session| *session != parent));
        return (local.into_iter().collect(), Some(parent));
    }
    let order = [session, thread];
    let mut local = Vec::new();
    for id in order.into_iter().flatten() {
        if Some(id) != parent && !local.contains(&id) {
            local.push(id);
        }
    }
    (local, parent)
}

fn native_soft_failure_unbinds(report: &native_contract::RequestReport) -> bool {
    if report.success || report.account_id.is_empty()
        || report.error.as_deref() == Some("network_recovery_exhausted") {
        return false;
    }
    // The full upstream body decides request scope. A generic credential-scope
    // hint must not override Go's 400/invalid-request classification.
    if report
        .diagnostics
        .as_ref()
        .is_some_and(|context| context.upstream_request_scoped)
    {
        return false;
    }
    let message = report.error_message.as_deref().unwrap_or_default();
    let code = report.error.as_deref().unwrap_or_default();
    // Actual credential scope (including HTTP 401 authentication_error),
    // invalid_grant, Cloudflare, and model failures win over request faults.
    if native_report_model_unavailable(report)
        || report.error_message.as_deref().is_some_and(|message| {
            native_api::upstream_errors::model_unavailable_message(
                report.status,
                message,
                &report.upstream_model,
            )
        })
        || report.credential_scope
        || matches!(report.status, 400 | 401)
            && (code.to_ascii_lowercase().contains("invalid_grant")
                || message.to_ascii_lowercase().contains("invalid_grant"))
        || native_api::diagnostics::is_cloudflare_challenge(message)
        || matches!(report.status, 402 | 429)
    {
        return true;
    }
    fn request_code(code: &str) -> bool {
        matches!(
            code.trim().to_ascii_lowercase().as_str(),
            "cyber_policy"
                | "context_length_exceeded"
                | "message_too_big"
                | "string_above_max_length"
                | "invalid_prompt"
                | "invalid_value"
                | "unsupported_value"
                | "invalid_request"
                | "invalid_request_error"
                | "bad_request_error"
                | "previous_response_not_found"
                | "request_scoped"
                | "connection_lifecycle"
                | "client_cancelled"
                | "client_disconnected"
                | "client_interrupted"
        )
    }
    if report.error.as_deref().is_some_and(request_code) {
        return false;
    }
    if let Some(message) = &report.error_message {
        if let Ok(value) = serde_json::from_str::<Value>(message) {
            if [
                "/error/code",
                "/error/type",
                "/code",
                "/type",
                "/response/error/code",
                "/response/error/type",
                "/body/error/code",
                "/body/error/type",
            ]
            .iter()
            .any(|path| {
                value
                    .pointer(path)
                    .and_then(Value::as_str)
                    .is_some_and(request_code)
            }) {
                return false;
            }
        }
        let message = message.to_ascii_lowercase();
        if message.contains("item with id")
            && message.contains("not found")
            && message.contains("items are not persisted when `store` is set to false")
        {
            return false;
        }
    }
    // HTTP completion retains its numbered status wrapper, not the upstream
    // error code. After the actual body has been classified above, these
    // normally request-scoped statuses may only reach here for Go's model,
    // grant, or challenge exceptions. Local errors never use this wrapper.
    if matches!(report.status, 400 | 409 | 413 | 422)
        && report.error.as_deref() == Some(format!("upstream_http_{}", report.status).as_str())
    {
        return true;
    }
    // Local cancellation, transport/preparation failures, and caller parameter
    // errors do not establish an unhealthy credential. Keep the same boundary
    // used by the host's real upstream cooldown recording.
    native_recorded_failure_cools_account(report)
}

include!("codex_local_access_session_affinity.rs");

impl NativeHostBridge {
    async fn record_soft_binding_result(&self, report: &native_contract::RequestReport) {
        if !self.session_affinity_enabled.load(Ordering::Acquire) {
            return;
        }
        let Some(context) = &report.diagnostics else {
            return;
        };
        if !report.success && !native_soft_failure_unbinds(report) {
            return;
        }
        let mut bindings = self.bindings.lock().await;
        if !self.session_affinity_enabled.load(Ordering::Acquire) {
            return;
        }
        // A late completion for a manually released binding must not touch
        // a later binding of the same session, even back to the same account.
        let trace = context.attempts.iter().rev()
            .find(|attempt| attempt.transport != "preflight")
            .and_then(|attempt| attempt.session_affinity);
        let (session, thread, parent) = if let Some(identity) = &context.routing_identity {
            (
                identity.session_id.as_deref(),
                identity.thread_id.as_deref(),
                identity.parent_thread_id.as_deref(),
            )
        } else {
            (
                context.client_session_id.as_deref(),
                context.client_thread_id.as_deref(),
                None,
            )
        };
        let (local, _) = native_soft_binding_ids(session, thread, parent);
        for id in local {
            let key = native_soft_binding_key(&report.caller.id, &report.requested_model, id);
            if let Some(entry) = bindings.entries.get(key.as_str()) {
                if entry.account != report.account_id || trace.is_some_and(|t| {
                    t.binding != entry.id && t.alias != Some(entry.id)
                }) {
                    continue;
                }
                if report.success {
                    bindings.touch(&key, now_ms());
                } else {
                    bindings.remove(&key);
                }
            }
        }
    }
}
