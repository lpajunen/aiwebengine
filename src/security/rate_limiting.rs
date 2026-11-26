// Rate Limiting Module
// Provides token bucket rate limiting with per-IP and per-user limits

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;

use tracing::{debug, info, warn};

use crate::security::{
    SecurityAuditor, SecurityEvent, SecurityEventType, SecuritySeverity, ThreatDetector,
};

/// Rate limit configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RateLimitConfig {
    /// Maximum tokens in the bucket
    pub max_tokens: u32,
    /// Token refill rate (tokens per second)
    pub refill_rate: f64,
    /// Window duration for rate limiting
    pub window_duration: Duration,
    /// Burst allowance (extra tokens beyond normal rate)
    pub burst_allowance: u32,
    /// Enable/disable rate limiting
    pub enabled: bool,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            max_tokens: 100,
            refill_rate: 10.0, // 10 requests per second
            window_duration: Duration::minutes(1),
            burst_allowance: 20,
            enabled: true,
        }
    }
}

/// Token bucket for rate limiting
#[derive(Debug, Clone)]
pub struct TokenBucket {
    /// Current number of tokens
    tokens: f64,
    /// Maximum number of tokens
    max_tokens: f64,
    /// Token refill rate (tokens per second)
    refill_rate: f64,
    /// Last refill timestamp
    last_refill: DateTime<Utc>,
    /// Total requests made
    total_requests: u64,
    /// Rejected requests due to rate limiting
    rejected_requests: u64,
}

impl TokenBucket {
    pub fn new(max_tokens: u32, refill_rate: f64) -> Self {
        Self {
            tokens: max_tokens as f64,
            max_tokens: max_tokens as f64,
            refill_rate,
            last_refill: Utc::now(),
            total_requests: 0,
            rejected_requests: 0,
        }
    }

    /// Attempt to consume tokens from the bucket
    pub fn consume(&mut self, tokens: u32) -> bool {
        self.refill();
        self.total_requests += 1;

        if self.tokens >= tokens as f64 {
            self.tokens -= tokens as f64;
            true
        } else {
            self.rejected_requests += 1;
            false
        }
    }

    /// Refill tokens based on elapsed time
    fn refill(&mut self) {
        let now = Utc::now();
        let elapsed = now.signed_duration_since(self.last_refill);
        let elapsed_seconds = elapsed.num_milliseconds() as f64 / 1000.0;

        if elapsed_seconds > 0.0 {
            let tokens_to_add = elapsed_seconds * self.refill_rate;
            self.tokens = (self.tokens + tokens_to_add).min(self.max_tokens);
            self.last_refill = now;
        }
    }

    /// Get current token count
    pub fn available_tokens(&mut self) -> f64 {
        self.refill();
        self.tokens
    }

    /// Get usage statistics
    pub fn stats(&self) -> (u64, u64, f64) {
        let success_rate = if self.total_requests > 0 {
            ((self.total_requests - self.rejected_requests) as f64 / self.total_requests as f64)
                * 100.0
        } else {
            100.0
        };
        (self.total_requests, self.rejected_requests, success_rate)
    }
}

/// Rate limit key type
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RateLimitKey {
    /// Rate limit by IP address
    IpAddress(String),
    /// Rate limit by user ID
    UserId(String),
    /// Failed sign-ins against one account, whoever they came from.
    ///
    /// Separate from [`RateLimitKey::IpAddress`] because the two answer
    /// different questions: per-IP limits stop one caller guessing quickly,
    /// and nothing stops a thousand callers guessing at one account slowly.
    LoginFailure(String),
    /// Dynamic client registrations from one address.
    ///
    /// Registration is unauthenticated by design — it is how an MCP client
    /// onboards — so the only thing bounding how many rows a caller can write
    /// into `oauth_clients` is this.
    ClientRegistration(String),
    /// Git pulls and pushes by one account.
    ///
    /// Every other operation of this weight in the engine is bounded and this
    /// was not: one pull downloads an archive, expands it and rewrites a
    /// script's whole tree, and nothing stopped an editor from asking for that
    /// in a loop. Keyed by account rather than address because it is an
    /// authenticated operation, and the account is what the budget should
    /// follow across whatever network the caller is on.
    GitSync(String),
    /// Delegated work started by an inbound message, per sender.
    ///
    /// The only budget in the engine whose spender is chosen by whoever sends
    /// the message rather than by whoever holds the account. A webhook is
    /// reachable by anyone, so without this a linked sender is a way to run
    /// somebody's agent in a loop — and an agent turn is a model call, which
    /// is somebody's money.
    ///
    /// Keyed by the binding rather than by the account on purpose. Either way
    /// an attacker who knows a linked sender can spend that person's budget,
    /// because the trigger is attacker-controllable by definition; keying it
    /// this way at least keeps the damage to the one channel rather than
    /// stopping every other way that person's agent runs.
    ChannelTrigger(String),
    /// Requests to a `sender` route, per link.
    ///
    /// The caller here proved it holds the token the person linked, so unlike
    /// [`Self::ChannelTrigger`] the spender is the person's own software, not
    /// whoever can reach a webhook. It is still keyed by the link, so one
    /// connected agent stuck in a loop stops itself and not every other way
    /// that person's solution is used.
    SenderRequest(String),
    /// Engine operations that change something, by one account.
    ///
    /// Every write through the operation table — `write_file`, `deploy_script`,
    /// `delete_user` — whether it came from `/engine/*`, `/mcp` or
    /// `engine.call`. Reads are not counted. An agent working for somebody
    /// writes in bursts and then reads; one stuck in a loop writes without
    /// stopping, and this is what stops it. Keyed by account, as `GitSync` is.
    Operation(String),
    /// One of a script's own budgets (`rateLimit.consume`).
    ///
    /// The script names the bucket and its size; the engine decides whose it
    /// is (`who`) from the request it judged, so a script cannot be talked
    /// into spending somebody else's allowance or into giving a caller a
    /// fresh one by trusting a header. Scoped by script, so two solutions
    /// naming a bucket alike do not share it.
    Script {
        script: String,
        bucket: String,
        who: String,
    },
    /// Rate limit by endpoint/resource
    Endpoint(String),
    /// Rate limit by user and endpoint combination
    UserEndpoint(String, String),
    /// Rate limit by IP and endpoint combination
    IpEndpoint(String, String),
    /// Global rate limit
    Global,
}

impl RateLimitKey {
    pub fn as_string(&self) -> String {
        match self {
            RateLimitKey::IpAddress(ip) => format!("ip:{}", ip),
            RateLimitKey::UserId(user_id) => format!("user:{}", user_id),
            RateLimitKey::LoginFailure(account) => format!("login_failure:{}", account),
            RateLimitKey::ClientRegistration(ip) => format!("client_registration:{}", ip),
            RateLimitKey::GitSync(user) => format!("git_sync:{}", user),
            RateLimitKey::ChannelTrigger(binding) => format!("channel_trigger:{}", binding),
            RateLimitKey::SenderRequest(binding) => format!("sender_request:{}", binding),
            RateLimitKey::Operation(user) => format!("operation:{}", user),
            RateLimitKey::Script {
                script,
                bucket,
                who,
            } => format!("script:{}:{}:{}", script, bucket, who),
            RateLimitKey::Endpoint(endpoint) => format!("endpoint:{}", endpoint),
            RateLimitKey::UserEndpoint(user_id, endpoint) => {
                format!("user_endpoint:{}:{}", user_id, endpoint)
            }
            RateLimitKey::IpEndpoint(ip, endpoint) => format!("ip_endpoint:{}:{}", ip, endpoint),
            RateLimitKey::Global => "global".to_string(),
        }
    }
}

/// Rate limit result
#[derive(Debug, Clone)]
pub struct RateLimitResult {
    /// Whether the request was allowed
    pub allowed: bool,
    /// Number of tokens consumed
    pub tokens_consumed: u32,
    /// Remaining tokens in bucket
    pub remaining_tokens: f64,
    /// Time until next token refill (seconds)
    pub retry_after: Option<f64>,
    /// Rate limit key used
    pub key: RateLimitKey,
    /// Configuration used
    pub config: RateLimitConfig,
}

use sqlx::{PgPool, Row};

/// Rate limiter with multiple bucket types
pub struct RateLimiter {
    /// Database pool
    pool: PgPool,
    /// Configuration by key type
    configs: HashMap<String, RateLimitConfig>,
    /// Default configuration
    default_config: RateLimitConfig,
    /// Threat detector for integration
    threat_detector: Option<Arc<ThreatDetector>>,
    /// Security auditor for logging
    security_auditor: Option<Arc<SecurityAuditor>>,
}

/// The limiter this process shares, for callers reached from more than one
/// entry point.
///
/// The auth surface takes its limiter through `AppState`, which works because
/// every one of those handlers has that state. A git pull is reached from an
/// HTTP handler and an MCP tool that share none, so the budget has to be
/// findable without it — and it has to be *one* budget, or the two entry points
/// would each hand out a full allowance.
static SHARED: std::sync::OnceLock<std::sync::Arc<RateLimiter>> = std::sync::OnceLock::new();

/// Set at startup. Later calls are ignored, as elsewhere in the engine.
pub fn initialize_shared(limiter: std::sync::Arc<RateLimiter>) -> bool {
    SHARED.set(limiter).is_ok()
}

/// The shared limiter, or `None` before startup has set one — which is what a
/// unit test sees, and where the caller carries on rather than refusing work it
/// has no budget to check against.
pub fn shared() -> Option<std::sync::Arc<RateLimiter>> {
    SHARED.get().cloned()
}

impl RateLimiter {
    pub fn new(pool: PgPool) -> Self {
        let mut configs = HashMap::new();

        // Per-IP rate limiting (stricter)
        configs.insert(
            "ip".to_string(),
            RateLimitConfig {
                max_tokens: 60,
                refill_rate: 1.0, // 1 request per second
                window_duration: Duration::minutes(1),
                burst_allowance: 10,
                enabled: true,
            },
        );

        // Per-user rate limiting (more permissive)
        configs.insert(
            "user".to_string(),
            RateLimitConfig {
                max_tokens: 200,
                refill_rate: 5.0, // 5 requests per second
                window_duration: Duration::minutes(1),
                burst_allowance: 50,
                enabled: true,
            },
        );

        // Failed sign-ins per account. Ten wrong guesses, then one more every
        // five minutes: enough that a person who mistypes their password is
        // never locked out, and little enough that guessing an account's
        // password is not a thing you can do from a thousand addresses either.
        configs.insert(
            "login_failure".to_string(),
            RateLimitConfig {
                max_tokens: 10,
                refill_rate: 1.0 / 300.0,
                window_duration: Duration::hours(1),
                burst_allowance: 0,
                enabled: true,
            },
        );

        // Dynamic client registrations from one address. Ten to start with,
        // then one more every ten minutes: an MCP client registers once and a
        // developer wiring one up registers a handful, while a caller minting
        // clients in a loop stops being able to after the first few seconds.
        configs.insert(
            "client_registration".to_string(),
            RateLimitConfig {
                max_tokens: 10,
                refill_rate: 1.0 / 600.0,
                window_duration: Duration::hours(1),
                burst_allowance: 0,
                enabled: true,
            },
        );

        // Git sync. Generous enough that a person iterating on a solution —
        // pull, edit, push, check — never notices, and small enough that a
        // caller looping over pulls stops after the first minute. Each one is
        // an archive download and a tree rewrite, so the cost being bounded is
        // real rather than nominal.
        configs.insert(
            "git_sync".to_string(),
            RateLimitConfig {
                max_tokens: 60,
                refill_rate: 1.0 / 10.0,
                window_duration: Duration::hours(1),
                burst_allowance: 0,
                enabled: true,
            },
        );

        // Delegated work started by one linked sender. Thirty to start with,
        // then one more every thirty seconds: a person having a conversation
        // with an agent over Telegram never reaches it, and a caller replaying
        // a webhook stops within the minute. Deliberately tighter than the
        // budgets above, because each of these is a model call somebody else
        // pays for.
        configs.insert(
            "channel_trigger".to_string(),
            RateLimitConfig {
                max_tokens: 30,
                refill_rate: 1.0 / 30.0,
                window_duration: Duration::hours(1),
                burst_allowance: 0,
                enabled: true,
            },
        );

        // Requests from one linked sender's own credential. A hundred and
        // twenty to start with, then two a second: an agent posting a batch
        // of cards or polling for answers stays inside it, and one stuck in
        // a loop is held to a rate the engine shrugs off. Looser than a
        // trigger, because the caller proved it is the person's software.
        configs.insert(
            "sender_request".to_string(),
            RateLimitConfig {
                max_tokens: 120,
                refill_rate: 2.0,
                window_duration: Duration::hours(1),
                burst_allowance: 0,
                enabled: true,
            },
        );

        // Engine operations that write, per account. Two hundred to start
        // with, then one every five seconds: an author working through a
        // solution — write, check, test, deploy — stays well inside it, and a
        // loop that never stops writing is held to twelve a minute once the
        // burst is spent.
        configs.insert(
            "operation".to_string(),
            RateLimitConfig {
                max_tokens: 200,
                refill_rate: 1.0 / 5.0,
                window_duration: Duration::hours(1),
                burst_allowance: 0,
                enabled: true,
            },
        );

        // Per-endpoint rate limiting
        configs.insert(
            "endpoint".to_string(),
            RateLimitConfig {
                max_tokens: 1000,
                refill_rate: 20.0, // 20 requests per second
                window_duration: Duration::minutes(1),
                burst_allowance: 100,
                enabled: true,
            },
        );

        Self {
            pool,
            configs,
            default_config: RateLimitConfig::default(),
            threat_detector: None,
            security_auditor: None,
        }
    }

    /// Set threat detector for integration
    pub fn with_threat_detector(mut self, threat_detector: Arc<ThreatDetector>) -> Self {
        self.threat_detector = Some(threat_detector);
        self
    }

    /// Set security auditor for logging
    pub fn with_security_auditor(mut self, security_auditor: Arc<SecurityAuditor>) -> Self {
        self.security_auditor = Some(security_auditor);
        self
    }

    /// The budget configured for a named bucket — "ip", "login_failure",
    /// "client_registration", "git_sync", "endpoint", "user", "global".
    ///
    /// Exists so the limits this engine publishes are read from the limiter it
    /// is running rather than retyped into a document beside it.
    pub fn config_named(&self, name: &str) -> Option<RateLimitConfig> {
        self.configs.get(name).cloned()
    }

    /// Check rate limit for a key
    pub async fn check_rate_limit(&self, key: RateLimitKey, tokens: u32) -> RateLimitResult {
        let config = self.get_config(&key);
        let key_str = key.as_string();

        if !config.enabled {
            return RateLimitResult {
                allowed: true,
                tokens_consumed: 0,
                remaining_tokens: config.max_tokens as f64,
                retry_after: None,
                key,
                config,
            };
        }

        // Database operations
        let (allowed, remaining_tokens, retry_after) =
            match self.process_rate_limit(&key_str, tokens, &config).await {
                Ok(result) => result,
                Err(e) => {
                    warn!("Rate limit DB error: {}", e);
                    // Fail open
                    (true, config.max_tokens as f64, None)
                }
            };

        let result = RateLimitResult {
            allowed,
            tokens_consumed: if allowed { tokens } else { 0 },
            remaining_tokens,
            retry_after,
            key: key.clone(),
            config: config.clone(),
        };

        // Log rate limit events
        if !allowed {
            warn!("Rate limit exceeded for key: {}", key.as_string());
            self.log_rate_limit_violation(&key, &result).await;
        } else {
            debug!("Rate limit check passed for key: {}", key.as_string());
        }

        result
    }

    /// Spend from one of a script's own budgets, sized as the script says.
    ///
    /// The size travels with each call rather than being configured, because
    /// it belongs to the solution: a sign-up form and an expensive model call
    /// want different budgets, and only the script knows which it is. Fails
    /// open on a database error, like every other budget here, and an
    /// exhausted script budget is the script's business rather than a
    /// security event, so it is not reported to the auditor.
    pub async fn consume_script_budget(
        &self,
        key: RateLimitKey,
        cost: u32,
        capacity: u32,
        window_seconds: u32,
    ) -> RateLimitResult {
        let config = RateLimitConfig {
            max_tokens: capacity,
            refill_rate: f64::from(capacity) / f64::from(window_seconds.max(1)),
            window_duration: Duration::seconds(i64::from(window_seconds)),
            burst_allowance: 0,
            enabled: true,
        };
        let (allowed, remaining_tokens, retry_after) = match self
            .process_rate_limit(&key.as_string(), cost, &config)
            .await
        {
            Ok(result) => result,
            Err(e) => {
                warn!("Rate limit DB error: {}", e);
                (true, f64::from(capacity), None)
            }
        };
        RateLimitResult {
            allowed,
            tokens_consumed: if allowed { cost } else { 0 },
            remaining_tokens,
            retry_after,
            key,
            config,
        }
    }

    /// What a key has left, without spending any of it.
    ///
    /// A failure counter has to answer two different questions — "has this
    /// account failed too often?" before an attempt and "it failed again"
    /// after one — and spending a token to ask the first would throttle
    /// precisely the accounts that never fail.
    pub async fn remaining_tokens(&self, key: &RateLimitKey) -> f64 {
        let config = self.get_config(key);
        if !config.enabled {
            return config.max_tokens as f64;
        }

        let row = sqlx::query("SELECT tokens, last_refill FROM rate_limits WHERE key = $1")
            .bind(key.as_string())
            .fetch_optional(&self.pool)
            .await;

        let row = match row {
            Ok(Some(row)) => row,
            // No row is a key that has never been spent against, and an
            // unreachable database fails open the way `check_rate_limit` does.
            Ok(None) => return config.max_tokens as f64,
            Err(e) => {
                warn!("Rate limit DB error: {}", e);
                return config.max_tokens as f64;
            }
        };

        let tokens: f64 = row.try_get("tokens").unwrap_or(config.max_tokens as f64);
        let last_refill: DateTime<Utc> = row.try_get("last_refill").unwrap_or_else(|_| Utc::now());
        let elapsed = Utc::now().signed_duration_since(last_refill);
        let elapsed_seconds = elapsed.num_milliseconds() as f64 / 1000.0;

        (tokens + elapsed_seconds.max(0.0) * config.refill_rate).min(config.max_tokens as f64)
    }

    async fn process_rate_limit(
        &self,
        key: &str,
        tokens: u32,
        config: &RateLimitConfig,
    ) -> Result<(bool, f64, Option<f64>), sqlx::Error> {
        let mut tx = self.pool.begin().await?;

        let row = sqlx::query(
            "SELECT tokens, last_refill, total_requests, rejected_requests FROM rate_limits WHERE key = $1 FOR UPDATE"
        )
        .bind(key)
        .fetch_optional(&mut *tx)
        .await?;

        let (mut current_tokens, last_refill, mut total_requests, mut rejected_requests) =
            if let Some(row) = row {
                let tokens: f64 = row.get("tokens");
                let last_refill: DateTime<Utc> = row.get("last_refill");
                let total: i64 = row.get("total_requests");
                let rejected: i64 = row.get("rejected_requests");
                (tokens, last_refill, total, rejected)
            } else {
                (config.max_tokens as f64, Utc::now(), 0i64, 0i64)
            };

        // Refill logic
        let now = Utc::now();
        let elapsed = now.signed_duration_since(last_refill);
        let elapsed_seconds = elapsed.num_milliseconds() as f64 / 1000.0;

        if elapsed_seconds > 0.0 {
            let tokens_to_add = elapsed_seconds * config.refill_rate;
            current_tokens = (current_tokens + tokens_to_add).min(config.max_tokens as f64);
        }

        // Consume logic
        let allowed = if current_tokens >= tokens as f64 {
            current_tokens -= tokens as f64;
            true
        } else {
            rejected_requests += 1;
            false
        };

        total_requests += 1;

        // Update DB
        sqlx::query(
            "INSERT INTO rate_limits (key, tokens, last_refill, total_requests, rejected_requests)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (key) DO UPDATE SET
             tokens = $2, last_refill = $3, total_requests = $4, rejected_requests = $5",
        )
        .bind(key)
        .bind(current_tokens)
        .bind(now)
        .bind(total_requests)
        .bind(rejected_requests)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;

        let retry_after = if !allowed {
            Some(tokens as f64 / config.refill_rate)
        } else {
            None
        };

        Ok((allowed, current_tokens, retry_after))
    }

    /// Get configuration for a key
    fn get_config(&self, key: &RateLimitKey) -> RateLimitConfig {
        let config_key = match key {
            RateLimitKey::IpAddress(_) => "ip",
            RateLimitKey::UserId(_) => "user",
            RateLimitKey::LoginFailure(_) => "login_failure",
            RateLimitKey::ClientRegistration(_) => "client_registration",
            RateLimitKey::GitSync(_) => "git_sync",
            RateLimitKey::ChannelTrigger(_) => "channel_trigger",
            RateLimitKey::SenderRequest(_) => "sender_request",
            RateLimitKey::Operation(_) => "operation",
            // Sized by the script on every call; see `consume_script_budget`.
            RateLimitKey::Script { .. } => "script",
            RateLimitKey::Endpoint(_) => "endpoint",
            RateLimitKey::UserEndpoint(_, _) => "user",
            RateLimitKey::IpEndpoint(_, _) => "ip",
            RateLimitKey::Global => "global",
        };

        self.configs
            .get(config_key)
            .cloned()
            .unwrap_or_else(|| self.default_config.clone())
    }

    /// Log rate limit violation
    async fn log_rate_limit_violation(&self, key: &RateLimitKey, result: &RateLimitResult) {
        if let Some(auditor) = &self.security_auditor {
            let mut event = SecurityEvent::new(
                SecurityEventType::RateLimitExceeded,
                SecuritySeverity::Medium,
                match key {
                    RateLimitKey::UserId(user_id) => Some(user_id.clone()),
                    RateLimitKey::UserEndpoint(user_id, _) => Some(user_id.clone()),
                    _ => None,
                },
            );

            // Set additional fields
            event.ip_address = match key {
                RateLimitKey::IpAddress(ip) => Some(ip.clone()),
                RateLimitKey::IpEndpoint(ip, _) => Some(ip.clone()),
                _ => None,
            };

            event.resource = match key {
                RateLimitKey::Endpoint(endpoint) => Some(endpoint.clone()),
                RateLimitKey::UserEndpoint(_, endpoint) => Some(endpoint.clone()),
                RateLimitKey::IpEndpoint(_, endpoint) => Some(endpoint.clone()),
                _ => None,
            };

            event.action = Some("rate_limit_check".to_string());

            event.error_message = Some(format!("Rate limit exceeded for {}", key.as_string()));

            // Add details
            event.details.insert(
                "tokens_requested".to_string(),
                result.tokens_consumed.to_string(),
            );
            event.details.insert(
                "remaining_tokens".to_string(),
                result.remaining_tokens.to_string(),
            );
            if let Some(retry_after) = result.retry_after {
                event
                    .details
                    .insert("retry_after".to_string(), retry_after.to_string());
            }
            event.details.insert(
                "max_tokens".to_string(),
                result.config.max_tokens.to_string(),
            );
            event.details.insert(
                "refill_rate".to_string(),
                result.config.refill_rate.to_string(),
            );

            auditor.log_event(event).await;
        }

        // Notify threat detector of potential abuse
        if let Some(_threat_detector) = &self.threat_detector {
            match key {
                RateLimitKey::IpAddress(ip) => {
                    // Could implement additional threat analysis here
                    debug!(
                        "Notifying threat detector of rate limit violation from IP: {}",
                        ip
                    );
                }
                RateLimitKey::UserId(user_id) => {
                    debug!(
                        "Notifying threat detector of rate limit violation from user: {}",
                        user_id
                    );
                }
                _ => {}
            }
        }
    }

    /// Update configuration for a key type
    pub fn update_config(&mut self, key_type: &str, config: RateLimitConfig) {
        self.configs.insert(key_type.to_string(), config);
        info!(
            "Updated rate limit configuration for key type: {}",
            key_type
        );
    }

    /// Get statistics for all buckets
    pub async fn get_statistics(&self) -> HashMap<String, (u64, u64, f64)> {
        let rows = sqlx::query("SELECT key, total_requests, rejected_requests FROM rate_limits")
            .fetch_all(&self.pool)
            .await
            .unwrap_or_default();

        let mut stats = HashMap::new();

        for row in rows {
            let key: String = row.get("key");
            let total: i64 = row.get("total_requests");
            let rejected: i64 = row.get("rejected_requests");

            let success_rate = if total > 0 {
                ((total - rejected) as f64 / total as f64) * 100.0
            } else {
                100.0
            };

            stats.insert(key, (total as u64, rejected as u64, success_rate));
        }

        stats
    }
    /// Clean up old buckets
    pub async fn cleanup_old_buckets(&self, max_age: Duration) {
        let cutoff = Utc::now() - max_age;

        let result = sqlx::query("DELETE FROM rate_limits WHERE last_refill < $1")
            .bind(cutoff)
            .execute(&self.pool)
            .await;

        match result {
            Ok(res) => {
                let count = res.rows_affected();
                if count > 0 {
                    info!("Cleaned up {} old rate limit buckets", count);
                }
            }
            Err(e) => {
                warn!("Failed to cleanup old rate limit buckets: {}", e);
            }
        }
    }

    /// Check multiple rate limits (e.g., both IP and user)
    pub async fn check_multiple_rate_limits(
        &self,
        keys: Vec<RateLimitKey>,
        tokens: u32,
    ) -> Vec<RateLimitResult> {
        let mut results = Vec::new();

        for key in keys {
            let result = self.check_rate_limit(key, tokens).await;
            results.push(result);
        }

        results
    }

    /// Check if any rate limit is exceeded
    pub async fn is_rate_limited(
        &self,
        keys: Vec<RateLimitKey>,
        tokens: u32,
    ) -> (bool, Vec<RateLimitResult>) {
        let results = self.check_multiple_rate_limits(keys, tokens).await;
        let rate_limited = results.iter().any(|r| !r.allowed);
        (rate_limited, results)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use tokio::time::{Duration as TokioDuration, sleep};

    /// Every DB-backed test gets its own bucket key.
    ///
    /// Redundant now that each test process holds a database of its own
    /// (`crate::test_db`), and kept because it costs nothing and the `logs` of
    /// a run under `cargo test` — one process for the whole binary — is the one
    /// place where these tests still share a `rate_limits` table.
    fn unique_key() -> RateLimitKey {
        RateLimitKey::IpAddress(format!("test-{}", uuid::Uuid::new_v4()))
    }

    fn test_pool() -> PgPool {
        crate::test_db::pool()
    }

    async fn drop_bucket(pool: &PgPool, key: &RateLimitKey) {
        let _ = sqlx::query("DELETE FROM rate_limits WHERE key = $1")
            .bind(key.as_string())
            .execute(pool)
            .await;
    }

    #[test]
    fn test_token_bucket_creation() {
        let mut bucket = TokenBucket::new(10, 1.0);
        assert_eq!(bucket.available_tokens(), 10.0);
    }

    #[test]
    fn test_token_consumption() {
        let mut bucket = TokenBucket::new(10, 1.0);

        assert!(bucket.consume(5));
        assert_eq!(bucket.available_tokens(), 5.0);

        assert!(bucket.consume(5));
        assert_eq!(bucket.available_tokens(), 0.0);

        assert!(!bucket.consume(1));
    }

    #[tokio::test]
    async fn test_token_refill() {
        let mut bucket = TokenBucket::new(10, 10.0); // 10 tokens per second

        // Consume all tokens. `before` is taken first so it can only predate the
        // bucket's own refill clock, which keeps the upper bound below conservative.
        let before = Instant::now();
        assert!(bucket.consume(10));
        assert_eq!(bucket.available_tokens(), 0.0);

        // Wait for refill
        sleep(TokioDuration::from_millis(100)).await;
        let available = bucket.available_tokens();
        let elapsed = before.elapsed().as_secs_f64();

        // The sleep lasts at least 100ms, so at 10 tokens/s at least one token is
        // back. The upper bound tracks the time that really elapsed rather than the
        // time we asked for — under parallel test load the sleep can overshoot, and
        // a fixed ceiling of 1.5 tokens is what made this fail on a loaded machine.
        assert!(available >= 0.9, "expected >= 0.9 tokens, got {available}");
        assert!(
            available <= elapsed * 10.0 + 0.1,
            "expected <= {} tokens after {elapsed:.3}s, got {available}",
            elapsed * 10.0 + 0.1
        );
    }

    #[test]
    fn test_rate_limit_key() {
        let ip_key = RateLimitKey::IpAddress("192.168.1.1".to_string());
        assert_eq!(ip_key.as_string(), "ip:192.168.1.1");

        let user_key = RateLimitKey::UserId("user123".to_string());
        assert_eq!(user_key.as_string(), "user:user123");

        let endpoint_key = RateLimitKey::Endpoint("/api/test".to_string());
        assert_eq!(endpoint_key.as_string(), "endpoint:/api/test");
    }

    #[tokio::test]
    async fn test_rate_limiter_basic() {
        let pool = test_pool();
        let limiter = RateLimiter::new(pool.clone());
        let key = unique_key();

        let result = limiter.check_rate_limit(key.clone(), 1).await;
        assert!(result.allowed);
        assert_eq!(result.tokens_consumed, 1);

        drop_bucket(&pool, &key).await;
    }

    #[tokio::test]
    async fn test_rate_limiter_exceed_limit() {
        let pool = test_pool();
        let limiter = RateLimiter::new(pool.clone());
        let key = unique_key();

        // Consume all tokens at once (IP config has 60 max tokens)
        let result = limiter.check_rate_limit(key.clone(), 60).await;
        assert!(result.allowed);

        // Ask for 30 rather than 1: the bucket is empty and refills at 1 token/s,
        // so this stays denied even if the two calls end up 30 seconds apart. At
        // 1 token the assertion silently depended on the test being scheduled
        // within a second of the previous line.
        let result = limiter.check_rate_limit(key.clone(), 30).await;
        assert!(!result.allowed);
        assert!(result.retry_after.is_some());

        drop_bucket(&pool, &key).await;
    }

    #[tokio::test]
    async fn test_multiple_rate_limits() {
        let pool = test_pool();
        let limiter = RateLimiter::new(pool.clone());
        let ip_key = unique_key();
        let user_key = RateLimitKey::UserId(format!("test-{}", uuid::Uuid::new_v4()));

        let results = limiter
            .check_multiple_rate_limits(vec![ip_key.clone(), user_key.clone()], 1)
            .await;
        assert_eq!(results.len(), 2);
        assert!(results[0].allowed);
        assert!(results[1].allowed);

        drop_bucket(&pool, &ip_key).await;
        drop_bucket(&pool, &user_key).await;
    }

    #[tokio::test]
    async fn test_rate_limiter_statistics() {
        let pool = test_pool();
        let limiter = RateLimiter::new(pool.clone());
        let key = unique_key();

        // Make some requests
        for _ in 0..5 {
            limiter.check_rate_limit(key.clone(), 1).await;
        }

        // Read back only this test's bucket; wiping the whole table would knock
        // the counters out from under any test running beside this one.
        let stats = limiter.get_statistics().await;
        let (total, rejected, success_rate) = stats
            .get(&key.as_string())
            .copied()
            .expect("statistics should include this test's bucket");
        assert_eq!(total, 5);
        assert_eq!(rejected, 0);
        assert_eq!(success_rate, 100.0);

        drop_bucket(&pool, &key).await;
    }

    #[tokio::test]
    async fn test_disabled_rate_limiting() {
        let pool = crate::test_db::pool();
        let mut limiter = RateLimiter::new(pool);

        // Disable IP rate limiting
        let config = RateLimitConfig {
            enabled: false,
            ..RateLimitConfig::default()
        };
        limiter.update_config("ip", config);

        let key = unique_key();

        // Should allow unlimited requests
        for _ in 0..1000 {
            let result = limiter.check_rate_limit(key.clone(), 1).await;
            assert!(result.allowed);
        }
    }
}
