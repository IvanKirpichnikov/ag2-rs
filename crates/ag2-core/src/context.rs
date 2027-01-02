//! Run configuration and invocation-local variables. Services live in Froodi.
use crate::{Error, Event, Scope};
use froodi::async_impl::Container;
use futures::future::BoxFuture;
use serde_json::Value;
use std::{
    collections::BTreeMap,
    sync::{Arc, RwLock},
};

/// How an invocation passes a binding to a delegated agent.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum VariableScope {
    Local,
    #[default]
    Copied,
    Shared,
}

#[derive(Clone)]
struct Declaration {
    key: String,
    value: Value,
    scope: Option<VariableScope>,
}

/// Trusted configuration. Later layers override individual values, preserving
/// previously declared scopes. Do not construct this from untrusted input.
#[derive(Default, Clone)]
pub struct RunOptions {
    declarations: Vec<Declaration>,
    plugins: Vec<crate::Plugin>,
    assembler: crate::Assembler,
    pub(crate) human: Option<crate::HumanInputHandler>,
    pub(crate) max_output_tokens: Option<u64>,
    prompt: Option<String>,
}

impl RunOptions {
    pub fn new() -> Self {
        Self::default()
    }
    /// Route questions from this run to a client. Tool approvals remain independent.
    pub fn human_input(mut self, handler: crate::HumanInputHandler) -> Self {
        self.human = Some(handler);
        self
    }
    /// Append a run-scoped plugin after those installed at earlier levels.
    pub fn plugin(mut self, plugin: crate::Plugin) -> Self {
        self.plugins.push(plugin);
        self
    }
    /// Append to the assembly pipeline, after policies from earlier levels.
    pub fn policy(mut self, policy: impl crate::AssemblyPolicy) -> Self {
        self.assembler.push(policy);
        self
    }
    pub fn assembler(mut self, assembler: crate::Assembler) -> Self {
        self.assembler.extend(&assembler);
        self
    }
    pub fn variable(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        self.declarations.push(Declaration {
            key: key.into(),
            value: value.into(),
            scope: None,
        });
        self
    }
    pub fn scoped(
        mut self,
        key: impl Into<String>,
        value: impl Into<Value>,
        scope: VariableScope,
    ) -> Self {
        self.declarations.push(Declaration {
            key: key.into(),
            value: value.into(),
            scope: Some(scope),
        });
        self
    }
    pub fn max_output_tokens(mut self, max: u64) -> Self {
        self.max_output_tokens = Some(max);
        self
    }
    /// Replace the static and dynamic prompt. Output schema instructions remain in force.
    pub fn prompt(mut self, text: impl Into<String>) -> Self {
        self.prompt = Some(text.into());
        self
    }
    pub(crate) fn extend(&mut self, other: Self) {
        self.declarations.extend(other.declarations);
        self.plugins.extend(other.plugins);
        self.assembler.extend(&other.assembler);
        if other.human.is_some() {
            self.human = other.human;
        }
        if other.max_output_tokens.is_some() {
            self.max_output_tokens = other.max_output_tokens;
        }
        if other.prompt.is_some() {
            self.prompt = other.prompt;
        }
    }

    pub(crate) fn resolve(&self, parent: Option<&Variables>) -> Result<RunContext, Error> {
        let mut bindings = BTreeMap::<String, Binding>::new();
        for d in &self.declarations {
            validate_key(&d.key)?;
            let previous = bindings.get(&d.key).and_then(|b| b.scope);
            check_scope(previous, d.scope)?;
            bindings.insert(
                d.key.clone(),
                Binding::new(d.value.clone(), d.scope.or(previous)),
            );
        }
        if let Some(parent) = parent {
            let inherited = parent.0.read().unwrap();
            for (key, binding) in &*inherited {
                let declared = bindings.get(key).and_then(|b| b.scope);
                let mut child = match binding.scope.unwrap_or_default() {
                    VariableScope::Local => continue,
                    VariableScope::Copied => Binding::new(binding.read(), binding.scope),
                    VariableScope::Shared => binding.clone(),
                };
                check_scope(child.scope, declared)?;
                // Inherited values win over the child's default values.
                child.scope = child.scope.or(declared);
                bindings.insert(key.clone(), child);
            }
            if bindings.iter().any(|(key, binding)| {
                binding.scope == Some(VariableScope::Shared)
                    && inherited.get(key).and_then(|b| b.scope) != Some(VariableScope::Shared)
            }) {
                return Err(Error::Config(
                    "only the root can declare shared variables".into(),
                ));
            }
        }
        Ok(RunContext {
            plugins: self.plugins.clone(),
            assembler: self.assembler.clone(),
            human: self.human.clone(),
            variables: Variables(Arc::new(RwLock::new(bindings))),
            max_output_tokens: self.max_output_tokens,
            prompt: self.prompt.clone(),
        })
    }
}

fn validate_key(key: &str) -> Result<(), Error> {
    if key.trim().is_empty() || key.starts_with("ag:") || key.starts_with("a2a:") {
        return Err(Error::Config("empty or reserved variable name".into()));
    }
    Ok(())
}

fn check_scope(
    current: Option<VariableScope>,
    declared: Option<VariableScope>,
) -> Result<(), Error> {
    if matches!((current, declared), (Some(a), Some(b)) if a != b) {
        return Err(Error::Config("variable scope cannot be changed".into()));
    }
    Ok(())
}

#[derive(Clone)]
struct Binding {
    scope: Option<VariableScope>,
    value: Arc<RwLock<Value>>,
}
impl Binding {
    fn new(value: Value, scope: Option<VariableScope>) -> Self {
        Self {
            scope,
            value: Arc::new(RwLock::new(value)),
        }
    }
    fn read(&self) -> Value {
        self.value.read().unwrap().clone()
    }
}

/// Clones refer to the same invocation. Only Shared bindings cross a
/// delegation by reference. A sequence of reads and writes is not atomic.
#[derive(Clone, Default)]
pub struct Variables(Arc<RwLock<BTreeMap<String, Binding>>>);
impl Variables {
    pub fn get(&self, key: &str) -> Option<Value> {
        self.0.read().unwrap().get(key).map(Binding::read)
    }
    pub fn set(&self, key: impl Into<String>, value: impl Into<Value>) -> Result<(), Error> {
        let key = key.into();
        validate_key(&key)?;
        let value = value.into();
        let mut variables = self.0.write().unwrap();
        if let Some(binding) = variables.get(&key) {
            *binding.value.write().unwrap() = value;
        } else {
            variables.insert(key, Binding::new(value, None));
        }
        Ok(())
    }
    pub fn snapshot(&self) -> BTreeMap<String, Value> {
        self.0
            .read()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.read()))
            .collect()
    }
}

pub(crate) struct RunContext {
    pub plugins: Vec<crate::Plugin>,
    pub assembler: crate::Assembler,
    pub human: Option<crate::HumanInputHandler>,
    pub variables: Variables,
    pub max_output_tokens: Option<u64>,
    pub prompt: Option<String>,
}

/// The event driving this run, earlier prompt fragments and explicitly
/// selected variables. This view cannot enumerate other invocation values.
#[derive(Clone)]
pub struct PromptContext {
    pub human: crate::HumanInput,
    pub event: Arc<Event>,
    pub conversation_id: Arc<str>,
    pub instructions: String,
    pub max_output_tokens: Option<u64>,
    variables: BTreeMap<String, Value>,
    container: Container,
}
impl PromptContext {
    pub fn variable(&self, key: &str) -> Option<&Value> {
        self.variables.get(key)
    }
    pub async fn get<T: Send + Sync + 'static>(&self) -> Result<Arc<T>, Error> {
        self.container
            .get::<T>()
            .await
            .map_err(|e| Error::Dependency(e.to_string()))
    }
}

type Render = Arc<dyn Fn(PromptContext) -> BoxFuture<'static, Result<String, Error>> + Send + Sync>;
#[derive(Clone)]
pub(crate) struct DynamicPrompt {
    names: Vec<String>,
    render: Render,
}
impl DynamicPrompt {
    pub fn new<F, Fut>(names: &[&str], render: F) -> Self
    where
        F: Fn(PromptContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<String, Error>> + Send + 'static,
    {
        Self {
            names: names.iter().map(|s| s.to_string()).collect(),
            render: Arc::new(move |ctx| Box::pin(render(ctx))),
        }
    }
    pub async fn render(
        &self,
        event: Arc<Event>,
        id: &str,
        scope: &Scope,
        run: &RunContext,
        instructions: &str,
    ) -> Result<String, Error> {
        let variables = self
            .names
            .iter()
            .filter_map(|k| run.variables.get(k).map(|v| (k.clone(), v)))
            .collect();
        (self.render)(PromptContext {
            human: crate::HumanInput::bind(run.human.as_ref(), id, None, scope),
            event,
            conversation_id: id.into(),
            instructions: instructions.into(),
            variables,
            container: scope.container.clone(),
            max_output_tokens: run.max_output_tokens,
        })
        .await
    }
}
