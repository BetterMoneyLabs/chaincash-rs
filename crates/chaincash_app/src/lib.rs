use std::collections::HashMap;
use std::sync::Arc;

use chaincash_offchain::node::node_from_config;
use chaincash_predicate::predicates::Predicate;
use chaincash_server::Server;
use chaincash_services::{scanner::start_scanner, ServerState};
use chaincash_store::{ChainCashStore, Update};
use config::{Environment, File};
use thiserror::Error;
use tracing::info;

#[derive(Error, Debug)]
pub enum Error {
    #[error(transparent)]
    Store(#[from] chaincash_store::Error),

    #[error(transparent)]
    Server(#[from] chaincash_server::Error),

    #[error(transparent)]
    Node(#[from] chaincash_offchain::node::NodeError),

    #[error("Failed to load chaincash predicates specified in config file")]
    LoadPredicate(#[from] chaincash_predicate::Error),

    #[error(transparent)]
    Config(#[from] config::ConfigError),
}

#[derive(serde::Deserialize, Debug)]
pub struct ChainCashConfig {
    server: chaincash_server::Config,
    store: chaincash_store::Config,
    node: chaincash_offchain::node::Config,
    acceptance: chaincash_predicate::Config,
}

impl ChainCashConfig {
    pub fn new() -> Result<Self, Error> {
        Self::load_from_paths("config/default", "config/local", None)
    }

    fn load_from_paths(
        default_path: &str,
        local_path: &str,
        env_override: Option<HashMap<String, String>>,
    ) -> Result<Self, Error> {
        let mut single_prefix_env = Environment::with_prefix("chaincash")
            .prefix_separator("_")
            .separator("__");
        let mut double_prefix_env = Environment::with_prefix("chaincash").separator("__");
        if let Some(env_map) = env_override {
            single_prefix_env = single_prefix_env.source(Some(env_map.clone()));
            double_prefix_env = double_prefix_env.source(Some(env_map));
        }

        let c = config::Config::builder()
            .add_source(File::with_name(default_path))
            .add_source(File::with_name(local_path).required(false))
            .add_source(single_prefix_env)
            .add_source(double_prefix_env)
            .build()?;

        Ok(c.try_deserialize()?)
    }
}

/// Facade class encompassing all components that make up the `chaincash` application.
pub struct ChainCashApp {
    config: ChainCashConfig,
}

impl ChainCashApp {
    pub fn new(config: ChainCashConfig) -> Self {
        Self { config }
    }

    pub async fn run(&self) -> Result<(), Error> {
        let store = ChainCashStore::open(&self.config.store.url)?;

        if store.has_updates()? {
            store.update()?;
        }

        let predicates = self
            .config
            .acceptance
            .predicates
            .iter()
            .map(Predicate::from_file)
            .collect::<Result<Vec<_>, _>>()?;

        info!("loaded {} predicates from files", predicates.len());

        let listener = listenfd::ListenFd::from_env()
            .take_tcp_listener(0)
            .unwrap()
            .unwrap_or_else(|| {
                std::net::TcpListener::bind(format!(
                    "{}:{}",
                    self.config.server.url, self.config.server.port
                ))
                .unwrap()
            });

        let node = node_from_config(&self.config.node)?;

        let state = Arc::new(ServerState::new(
            node,
            self.config.node.api_key(),
            store,
            predicates,
        )?);
        start_scanner(state.clone()).await.unwrap();
        Ok(Server::serve(listener, state).await?)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::PathBuf;

    use super::ChainCashConfig;

    fn workspace_config_paths() -> (String, String) {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let default_path = root.join("config/default").to_string_lossy().into_owned();
        let local_path = root
            .join("config/nonexistent-test-local")
            .to_string_lossy()
            .into_owned();
        (default_path, local_path)
    }

    #[test]
    fn loads_defaults_without_env_overrides() {
        let (default_path, local_path) = workspace_config_paths();
        let cfg =
            ChainCashConfig::load_from_paths(&default_path, &local_path, Some(HashMap::new()))
                .unwrap();

        assert_eq!(cfg.node.api_key(), "hello");
        assert_eq!(cfg.server.url, "127.0.0.1");
        assert_eq!(cfg.server.port, 8080);
        assert_eq!(cfg.store.url, "chaincash.sqlite");
    }

    #[test]
    fn double_underscore_env_vars_override_nested_keys() {
        let (default_path, local_path) = workspace_config_paths();
        let env = HashMap::from([
            (
                "CHAINCASH__NODE__API_KEY".to_owned(),
                "custom-api-key-123".to_owned(),
            ),
            ("CHAINCASH__SERVER__URL".to_owned(), "0.0.0.0".to_owned()),
            ("CHAINCASH__SERVER__PORT".to_owned(), "9090".to_owned()),
            (
                "CHAINCASH__STORE__URL".to_owned(),
                "custom.sqlite".to_owned(),
            ),
        ]);

        let cfg = ChainCashConfig::load_from_paths(&default_path, &local_path, Some(env)).unwrap();

        assert_eq!(cfg.node.api_key(), "custom-api-key-123");
        assert_eq!(cfg.server.url, "0.0.0.0");
        assert_eq!(cfg.server.port, 9090);
        assert_eq!(cfg.store.url, "custom.sqlite");
    }

    #[test]
    fn single_prefix_double_underscore_and_legacy_dot_env_vars_override_nested_keys() {
        let (default_path, local_path) = workspace_config_paths();

        let single_prefix_env = HashMap::from([(
            "CHAINCASH_NODE__API_KEY".to_owned(),
            "single-prefix-key".to_owned(),
        )]);
        let cfg =
            ChainCashConfig::load_from_paths(&default_path, &local_path, Some(single_prefix_env))
                .unwrap();
        assert_eq!(cfg.node.api_key(), "single-prefix-key");

        let legacy_dot_env = HashMap::from([(
            "CHAINCASH_NODE.API_KEY".to_owned(),
            "legacy-dot-key".to_owned(),
        )]);
        let cfg =
            ChainCashConfig::load_from_paths(&default_path, &local_path, Some(legacy_dot_env))
                .unwrap();
        assert_eq!(cfg.node.api_key(), "legacy-dot-key");
    }
}
