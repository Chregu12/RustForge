//! Cashier configuration

use std::sync::OnceLock;

static CONFIG: OnceLock<CashierConfig> = OnceLock::new();

/// Cashier configuration
#[derive(Clone)]
pub struct CashierConfig {
    /// Stripe secret key
    pub stripe_secret: String,
    /// Stripe publishable key
    pub stripe_key: String,
    /// Webhook secret for verifying signatures
    pub webhook_secret: Option<String>,
    /// Default currency (e.g., "usd")
    pub currency: String,
    /// Model table name for subscriptions
    pub subscription_table: String,
    /// Model table name for subscription items
    pub subscription_item_table: String,
    /// Default trial days
    pub trial_days: Option<i32>,
    /// Prorate when changing plans
    pub prorate: bool,
    /// Keep past due subscriptions active
    pub keep_past_due_active: bool,
}

impl std::fmt::Debug for CashierConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CashierConfig")
            .field("currency", &self.currency)
            .field("subscription_table", &self.subscription_table)
            .field("subscription_item_table", &self.subscription_item_table)
            .finish_non_exhaustive()
    }
}

impl Default for CashierConfig {
    fn default() -> Self {
        Self {
            stripe_secret: std::env::var("STRIPE_SECRET").unwrap_or_default(),
            stripe_key: std::env::var("STRIPE_KEY").unwrap_or_default(),
            webhook_secret: std::env::var("STRIPE_WEBHOOK_SECRET").ok(),
            currency: "usd".to_string(),
            subscription_table: "subscriptions".to_string(),
            subscription_item_table: "subscription_items".to_string(),
            trial_days: None,
            prorate: true,
            keep_past_due_active: false,
        }
    }
}

impl CashierConfig {
    /// Create a new configuration
    pub fn new(stripe_secret: &str, stripe_key: &str) -> Self {
        Self {
            stripe_secret: stripe_secret.to_string(),
            stripe_key: stripe_key.to_string(),
            ..Default::default()
        }
    }

    /// Set webhook secret
    pub fn webhook_secret(mut self, secret: &str) -> Self {
        self.webhook_secret = Some(secret.to_string());
        self
    }

    /// Set default currency
    pub fn currency(mut self, currency: &str) -> Self {
        self.currency = currency.to_string();
        self
    }

    /// Set default trial days
    pub fn trial_days(mut self, days: i32) -> Self {
        self.trial_days = Some(days);
        self
    }

    /// Set proration behavior
    pub fn prorate(mut self, prorate: bool) -> Self {
        self.prorate = prorate;
        self
    }
}

/// Set the global configuration
pub fn set_config(config: CashierConfig) -> &'static CashierConfig {
    CONFIG.get_or_init(|| config)
}

/// Get the global configuration
pub fn get_config() -> &'static CashierConfig {
    CONFIG.get_or_init(CashierConfig::default)
}

impl CashierConfig {
    /// Build a Stripe client with a strict rustls transport. Call this during
    /// boot before libraries that use a different process-wide provider.
    pub fn try_stripe_client(&self) -> crate::errors::CashierResult<stripe::Client> {
        use crate::errors::CashierError;
        rf_tls::install_default_provider().map_err(|e| CashierError::ConfigError(e.to_string()))?;
        stripe::ClientBuilder::new(self.stripe_secret.clone())
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .map_err(|_| CashierError::ConfigError("Cannot initialize Stripe".into()))
    }

    /// Convenience for previously validated configurations. Use
    /// `try_stripe_client` to propagate configuration failures.
    pub fn stripe_client(&self) -> stripe::Client {
        self.try_stripe_client()
            .expect("Stripe transport initialization failed")
    }
}
