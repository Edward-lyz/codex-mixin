use super::*;

#[derive(Clone, Debug, Default)]
pub struct ToolNameMap {
    upstream_to_codex: HashMap<String, CodexToolName>,
    custom_tools: HashSet<String>,
    tool_search_execution: HashMap<String, String>,
    /// The request declared the stable dispatcher for tools a client
    /// tool_search returned.
    loaded_tool_dispatcher: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CodexToolName {
    name: String,
    namespace: Option<String>,
}

impl ToolNameMap {
    pub fn insert(
        &mut self,
        upstream_name: String,
        codex_name: String,
    ) -> Result<(), GatewayError> {
        self.insert_mapping(
            upstream_name,
            CodexToolName {
                name: codex_name,
                namespace: None,
            },
        )
    }

    pub fn insert_namespaced(
        &mut self,
        upstream_name: String,
        namespace: String,
        codex_name: String,
    ) -> Result<(), GatewayError> {
        self.insert_mapping(
            upstream_name,
            CodexToolName {
                name: codex_name,
                namespace: Some(namespace),
            },
        )
    }

    fn insert_mapping(
        &mut self,
        upstream_name: String,
        codex_name: CodexToolName,
    ) -> Result<(), GatewayError> {
        if self.upstream_to_codex.contains_key(&upstream_name) {
            return Err(GatewayError::BadRequest(format!(
                "tool names collide after upstream sanitization: {upstream_name}"
            )));
        }
        self.upstream_to_codex.insert(upstream_name, codex_name);
        Ok(())
    }

    pub fn to_codex_name<'a>(&'a self, upstream_name: &'a str) -> &'a str {
        self.upstream_to_codex
            .get(upstream_name)
            .map(|name| name.name.as_str())
            .unwrap_or(upstream_name)
    }

    pub fn to_codex_namespace(&self, upstream_name: &str) -> Option<&str> {
        self.upstream_to_codex
            .get(upstream_name)
            .and_then(|name| name.namespace.as_deref())
    }

    pub fn insert_custom(
        &mut self,
        upstream_name: String,
        codex_name: String,
    ) -> Result<(), GatewayError> {
        self.insert(upstream_name.clone(), codex_name)?;
        self.custom_tools.insert(upstream_name.clone());
        Ok(())
    }

    pub fn is_custom(&self, upstream_name: &str) -> bool {
        self.custom_tools.contains(upstream_name)
    }

    /// Responses item-id prefix the official API requires for this tool's
    /// call item: `ctc` for freeform calls, `fc` for everything else.
    pub fn item_id_prefix(&self, upstream_name: &str) -> &'static str {
        if self.is_custom(upstream_name) {
            "ctc"
        } else {
            "fc"
        }
    }

    pub fn insert_tool_search(
        &mut self,
        upstream_name: String,
        codex_name: String,
        execution: String,
    ) -> Result<(), GatewayError> {
        self.insert(upstream_name.clone(), codex_name)?;
        self.tool_search_execution
            .insert(upstream_name.clone(), execution);
        Ok(())
    }

    pub fn tool_search_execution(&self, upstream_name: &str) -> Option<&str> {
        self.tool_search_execution
            .get(upstream_name)
            .map(String::as_str)
    }

    pub fn mark_loaded_tool_dispatcher(&mut self) {
        self.loaded_tool_dispatcher = true;
    }

    pub fn has_loaded_tool_dispatcher(&self) -> bool {
        self.loaded_tool_dispatcher
    }

    /// Resolve a forced function against this request's declarations. Never
    /// sanitize a choice in isolation: it could alias a different declaration.
    pub(crate) fn selected_function(&self, choice: &Value) -> Result<Option<&str>, GatewayError> {
        if choice["type"] != "function" {
            return Ok(None);
        }
        let namespace = match choice.get("namespace") {
            None => None,
            Some(Value::String(name)) if !name.is_empty() => Some(name.as_str()),
            Some(_) => {
                return Err(GatewayError::BadRequest(
                    "invalid function tool_choice namespace".to_owned(),
                ));
            }
        };
        let name = choice["name"]
            .as_str()
            .filter(|name| !name.is_empty())
            .and_then(|name| self.upstream_name_for_codex(namespace, name))
            .filter(|name| !self.is_custom(name) && self.tool_search_execution(name).is_none())
            .ok_or_else(|| {
                GatewayError::BadRequest("tool_choice must name an active function".to_owned())
            })?;
        Ok(Some(name))
    }

    /// Upstream name for a codex tool name (and optional namespace) returned
    /// by tool_search, the identity a dispatcher call carries.
    pub fn upstream_name_for_codex(&self, namespace: Option<&str>, name: &str) -> Option<&str> {
        self.upstream_to_codex.iter().find_map(|(upstream, codex)| {
            (codex.name == name && codex.namespace.as_deref() == namespace)
                .then_some(upstream.as_str())
        })
    }
}
