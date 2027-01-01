use crate::Error;
use froodi::{
    DefaultScope,
    async_impl::{Container, TypedContainer},
};
use std::sync::Arc;
use tokio::sync::OnceCell;

#[derive(Clone)]
pub(crate) struct AgentContext {
    pub session: Arc<Scope>,
    pub app: Arc<Scope>,
}
pub(crate) struct Scope {
    pub container: Container,
    owned: bool,
    closed: OnceCell<()>,
}
impl Scope {
    pub fn root() -> Arc<Self> {
        let typed = TypedContainer::new(froodi::registry!());
        Self::new(typed.into_container(), true)
    }
    pub fn new(container: Container, owned: bool) -> Arc<Self> {
        Arc::new(Self {
            container,
            owned,
            closed: OnceCell::new(),
        })
    }
    pub fn child(&self, scope: DefaultScope) -> Result<Arc<Self>, Error> {
        if self.closed.initialized() {
            return Err(Error::Closed);
        }
        let child = self
            .container
            .clone()
            .enter()
            .with_scope(scope)
            .build()
            .map_err(|e| Error::Dependency(e.to_string()))?;
        Ok(Self::new(child, true))
    }
    pub async fn close(&self) {
        if self.owned {
            self.closed.get_or_init(|| self.container.close()).await;
        }
    }
    pub fn closed(&self) -> bool {
        self.closed.initialized()
    }
}
impl Drop for Scope {
    fn drop(&mut self) {
        if self.owned
            && !self.closed()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            let container = self.container.clone();
            handle.spawn(async move {
                container.close().await;
            });
        }
    }
}
