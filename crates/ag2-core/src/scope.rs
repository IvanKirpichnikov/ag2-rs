use crate::Error;
use froodi::{
    DefaultScope,
    async_impl::{Container, TypedContainer},
};
use futures::{
    FutureExt,
    future::{BoxFuture, Shared},
};
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Clone)]
pub(crate) struct AgentContext {
    pub session: Arc<crate::agent::Session>,
    pub config: Arc<crate::agent::Config>,
}
pub(crate) struct Scope {
    pub container: Container,
    owned: bool,
    pub plugins: Mutex<crate::PluginCleanup>,
    pub closed: tokio_util::sync::CancellationToken,
    children: Mutex<Vec<Arc<Scope>>>,
    cleanup: OnceLock<Shared<BoxFuture<'static, ()>>>,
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
            plugins: Default::default(),
            closed: Default::default(),
            children: Mutex::default(),
            cleanup: OnceLock::new(),
        })
    }
    pub fn child(&self, scope: DefaultScope) -> Result<Arc<Self>, Error> {
        if self.cleanup.get().is_some() {
            return Err(Error::Closed);
        }
        let child = self
            .container
            .clone()
            .enter()
            .with_scope(scope)
            .build()
            .map_err(|e| Error::Dependency(e.to_string()))?;
        let child = Self::new(child, true);
        if matches!(scope, DefaultScope::Action | DefaultScope::Step) {
            self.track(child.clone())?;
        }
        Ok(child)
    }

    /// Keep in-flight actions alive until request cleanup, even when their
    /// futures are dropped by cancellation or a sibling returning an error.
    pub fn track(&self, child: Arc<Scope>) -> Result<(), Error> {
        let mut children = self.children.lock().unwrap();
        if self.cleanup.get().is_some() {
            return Err(Error::Closed);
        }
        children.retain(|c| !c.finished());
        children.push(child);
        Ok(())
    }
    fn finished(&self) -> bool {
        self.cleanup.get().is_some_and(|job| job.peek().is_some())
    }
    // A Froodi close takes the resolved set before awaiting finalizers. Keep
    // the same future so an interrupted close resumes that set exactly once.
    fn cleanup(&self) -> Shared<BoxFuture<'static, ()>> {
        let mut children = self.children.lock().unwrap();
        self.cleanup
            .get_or_init(|| {
                self.closed.cancel();
                let children = std::mem::take(&mut *children);
                let container = self.container.clone();
                let plugins = std::mem::take(&mut *self.plugins.lock().unwrap());
                async move {
                    for child in children.into_iter().rev() {
                        child.cleanup().await;
                    }
                    plugins.close().await;
                    container.close().await;
                }
                .boxed()
                .shared()
            })
            .clone()
    }
    pub async fn close(&self) {
        if self.owned {
            self.cleanup().await;
        }
    }
}
impl Drop for Scope {
    fn drop(&mut self) {
        if self.owned
            && !self.finished()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            handle.spawn(self.cleanup());
        }
    }
}
