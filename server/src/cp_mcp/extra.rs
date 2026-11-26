//! Extra control-plane tools an edition plugs in (EE: user workspace).
//!
//! OSS wires [`NoExtraCpTools`]; the EE composition root installs its provider
//! through [`SwappableCpExtraTools::install`], so every `AppState` clone, past
//! and future, sees it.

use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use serde_json::Value;
use uuid::Uuid;

#[async_trait]
pub trait CpExtraTools: Send + Sync {
    /// MCP tool definitions (`name`, `description`, `inputSchema`).
    fn definitions(&self) -> Vec<Value>;
    /// Runs `name` as `user_id`. `None` when the name is not this provider's.
    async fn call(&self, user_id: Uuid, name: &str, args: Value) -> Option<Result<Value, String>>;
}

pub struct NoExtraCpTools;

#[async_trait]
impl CpExtraTools for NoExtraCpTools {
    fn definitions(&self) -> Vec<Value> {
        Vec::new()
    }
    async fn call(&self, _: Uuid, _: &str, _: Value) -> Option<Result<Value, String>> {
        None
    }
}

pub struct SwappableCpExtraTools(RwLock<Arc<dyn CpExtraTools>>);

impl SwappableCpExtraTools {
    pub fn new(initial: Arc<dyn CpExtraTools>) -> Self {
        Self(RwLock::new(initial))
    }

    pub fn install(&self, new: Arc<dyn CpExtraTools>) {
        *self.0.write().expect("cp extra tools lock poisoned") = new;
    }

    pub fn get(&self) -> Arc<dyn CpExtraTools> {
        self.0.read().expect("cp extra tools lock poisoned").clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct One;
    #[async_trait]
    impl CpExtraTools for One {
        fn definitions(&self) -> Vec<Value> {
            vec![json!({"name": "cp_ws_list"})]
        }
        async fn call(&self, _: Uuid, name: &str, _: Value) -> Option<Result<Value, String>> {
            (name == "cp_ws_list").then(|| Ok(json!({"files": []})))
        }
    }

    #[tokio::test]
    async fn install_is_visible_to_a_clone_taken_before_the_install_call() {
        let cell = Arc::new(SwappableCpExtraTools::new(Arc::new(NoExtraCpTools)));
        let earlier = cell.clone();
        assert!(earlier.get().definitions().is_empty());
        cell.install(Arc::new(One));
        assert_eq!(earlier.get().definitions().len(), 1);
        assert!(earlier.get().call(Uuid::nil(), "cp_ws_list", json!({})).await.is_some());
        assert!(earlier.get().call(Uuid::nil(), "other", json!({})).await.is_none());
    }
}
