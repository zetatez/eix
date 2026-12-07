//! Machine-readable inventory of the RPC methods behind `/rpc` and `/api/v1`.
//!
//! Without a schema-reflection crate the shapes are declared here by hand. The
//! table is guarded by tests that check every name is a real dispatch arm and
//! every declared REST path is in the OpenAPI document, so this file cannot
//! drift silently. Methods whose payload is plugin- or ASR-defined stay in the
//! list with `documented: false` and a pointer to the module that owns them.

use serde::Serialize;
use serde_json::{json, Value};

use crate::server::required_scope;

#[derive(Debug, Clone, Serialize)]
pub struct RestEndpoint {
    pub method: &'static str,
    pub path: &'static str,
    pub status: u16,
}

#[derive(Debug, Clone, Serialize)]
pub struct MethodSpec {
    pub name: &'static str,
    pub group: &'static str,
    pub summary: &'static str,
    pub scope: &'static str,
    pub mutating: bool,
    pub documented: bool,
    pub rest: Vec<RestEndpoint>,
    pub params: Value,
    pub result: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<&'static str>,
}

impl MethodSpec {
    fn rest(mut self, method: &'static str, path: &'static str, status: u16) -> Self {
        self.rest.push(RestEndpoint {
            method,
            path,
            status,
        });
        self
    }
}

fn obj(required: &[&str], properties: Value) -> Value {
    json!({ "type": "object", "properties": properties, "required": required })
}

/// A params schema plus the struct it mirrors, for methods we describe fully.
fn d(
    name: &'static str,
    summary: &'static str,
    params: Value,
    result: Value,
    source: &'static str,
) -> MethodSpec {
    let scope = required_scope(name);
    MethodSpec {
        name,
        group: name.split('.').next().unwrap_or(name),
        summary,
        scope: scope.as_str(),
        mutating: scope != crate::store::TokenScope::Read,
        documented: true,
        rest: Vec::new(),
        params,
        result,
        source: Some(source),
    }
}

/// A method that exists but whose payload is owned by a plugin/ASR/session
/// subsystem with no stable struct worth mirroring.
fn u(name: &'static str, summary: &'static str, source: &'static str) -> MethodSpec {
    let scope = required_scope(name);
    MethodSpec {
        name,
        group: name.split('.').next().unwrap_or(name),
        summary,
        scope: scope.as_str(),
        mutating: scope != crate::store::TokenScope::Read,
        documented: false,
        rest: Vec::new(),
        params: obj(&[], json!({})),
        result: obj(&[], json!({})),
        source: Some(source),
    }
}

mod specs;

pub use specs::specs;

fn sample(schema: &Value) -> Value {
    match schema.get("type").and_then(Value::as_str) {
        Some("object") => {
            let mut out = serde_json::Map::new();
            let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
                return Value::Object(out);
            };
            let required = schema.get("required").and_then(Value::as_array);
            let is_required = |key: &str| {
                required.is_some_and(|list| list.iter().any(|item| item.as_str() == Some(key)))
            };
            for (key, sub) in properties {
                // Optional fields stay out unless the object is small enough
                // that showing them is more useful than a minimal body.
                // A field that carries an `examples` entry is shown with its
                // first example, so a value the generic sampler cannot invent
                // (`null` for an optional object) still appears in the body.
                let example = sub
                    .get("examples")
                    .and_then(Value::as_array)
                    .and_then(|list| list.first())
                    .cloned();
                if is_required(key) || properties.len() <= 2 || example.is_some() {
                    let value = example.unwrap_or_else(|| sample(sub));
                    out.insert(key.clone(), value);
                }
            }
            Value::Object(out)
        }
        Some("array") => match schema.get("items") {
            Some(items) => json!([sample(items)]),
            None => json!([]),
        },
        Some("integer") => json!(0),
        Some("number") => json!(0),
        Some("boolean") => json!(false),
        Some("null") => Value::Null,
        _ => json!("string"),
    }
}

fn rest_routes(specs: &[MethodSpec]) -> Vec<Value> {
    let mut routes = vec![json!({
        "method": "GET",
        "path": "/api/v1/health",
        "status": 200,
        "rpc": Value::Null,
        "note": "Liveness probe; the only unauthenticated REST route",
    })];
    for spec in specs {
        for endpoint in &spec.rest {
            routes.push(json!({
                "method": endpoint.method,
                "path": endpoint.path,
                "status": endpoint.status,
                "rpc": spec.name,
            }));
        }
    }
    routes.sort_by(|a, b| {
        let left = format!("{}{}", a["path"], a["method"]);
        let right = format!("{}{}", b["path"], b["method"]);
        left.cmp(&right)
    });
    routes
}

/// Type name for a schema, handling the `["string","null"]` union form.
fn type_label(schema: &Value) -> String {
    match schema.get("type") {
        Some(Value::String(name)) => name.clone(),
        Some(Value::Array(names)) => names
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("|"),
        Some(Value::Object(_)) | None => match schema {
            v if v.get("properties").is_some() => "object".to_string(),
            v if v.get("items").is_some() => "array".to_string(),
            _ => "any".to_string(),
        },
        Some(other) => other.to_string(),
    }
}

fn property_table(schema: &Value) -> String {
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return "_No parameters._\n".to_string();
    };
    if properties.is_empty() {
        return "_No parameters._\n".to_string();
    }
    let required = schema.get("required").and_then(Value::as_array);
    let is_required =
        |key: &str| required.is_some_and(|list| list.iter().any(|item| item.as_str() == Some(key)));
    let mut out = String::from("| Field | Type | Required | Notes |\n| --- | --- | --- | --- |\n");
    for (key, sub) in properties {
        let notes = sub
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .replace('|', "\\|");
        out.push_str(&format!(
            "| `{}` | {} | {} | {} |\n",
            key,
            type_label(sub),
            if is_required(key) { "yes" } else { "no" },
            notes
        ));
    }
    out
}

/// `{session_id}` → `$SESSION_ID`, so a shell example can be pasted as-is.
fn shell_path(path: &str) -> String {
    let mut out = String::new();
    let mut rest = path;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let Some(end) = rest[start..].find('}') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let name = &rest[start + 1..start + end];
        out.push('$');
        out.push_str(&name.to_uppercase());
        rest = &rest[start + end + 1..];
    }
    out.push_str(rest);
    out
}

/// Renders the whole method reference as curl-first sections. Kept in code so
/// the page cannot drift from the schemas the daemon actually serves.
pub fn method_reference_markdown() -> String {
    let mut out = String::new();
    out.push_str(
        "## Method reference\n\n\
         Every method below is called the same way: one `POST /rpc` with the method name and a JSON\n\
         object. Two variables keep the commands copy-pasteable:\n\n\
         ```bash\n\
         export EIX=http://127.0.0.1:7421\n\
         export EIX_TOKEN=$(cat ~/.config/eix/token 2>/dev/null || echo \"$EIX_TCP_TOKEN\")\n\
         ```\n\n\
         Each section shows the request, the parameters, the response, and the REST route when one\n\
         exists. Values in the `params` examples are the minimum that satisfies the schema: replace\n\
         `$SESSION_ID` and similar placeholders with real ids from `session.list`.\n\n",
    );
    let mut last_group = String::new();
    for spec in specs() {
        if spec.group != last_group {
            last_group = spec.group.to_string();
        }
        out.push_str(&format!("### `{}`\n\n", spec.name));
        out.push_str(&format!(
            "{}. Scope: `{}`.{}.\n\n",
            spec.summary.trim_end_matches('.'),
            spec.scope,
            if spec.mutating {
                " Mutating"
            } else {
                " Read-only"
            }
        ));

        let params_example = sample(&spec.params);
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": spec.name,
            "params": params_example,
        });
        out.push_str("```bash\n");
        out.push_str("curl -s \"$EIX/rpc\" \\\n");
        out.push_str("  -H \"Authorization: Bearer $EIX_TOKEN\" \\\n");
        out.push_str("  -H 'content-type: application/json' \\\n");
        out.push_str(&format!(
            "  -d '{}'\n",
            serde_json::to_string(&body).unwrap_or_default()
        ));
        out.push_str("```\n\n");

        out.push_str("**Parameters**\n\n");
        if spec.documented {
            out.push_str(&property_table(&spec.params));
        } else {
            // An empty table would read as "takes nothing", which is wrong for
            // a method whose payload is owned elsewhere.
            out.push_str(&format!(
                "Not declared here: the payload is owned by `{}`. The example above shows only the\n\
                 mandatory shape; read that module for the fields.\n",
                spec.source.unwrap_or("the owning module")
            ));
        }
        out.push('\n');

        out.push_str("**Response**\n\n");
        if spec.documented {
            out.push_str("```json\n");
            out.push_str(&serde_json::to_string_pretty(&sample(&spec.result)).unwrap_or_default());
            out.push_str("\n```\n\n");
        } else {
            out.push_str(&format!(
                "Payload owned by `{}`; fetch it with the method or read the module.\n\n",
                spec.source.unwrap_or("the owning module")
            ));
        }

        if let Some(endpoint) = spec.rest.first() {
            out.push_str(&format!(
                "**REST**: `{} {}` → `{}`\n\n",
                endpoint.method, endpoint.path, endpoint.status
            ));
            out.push_str("```bash\n");
            // Build the argv first and join at the end: appending a `\` before
            // knowing whether another line follows leaves a dangling
            // continuation on header-only requests.
            let mut lines = vec![
                format!(
                    "curl -s -X {} \"$EIX{}\"",
                    endpoint.method,
                    shell_path(endpoint.path)
                ),
                "  -H \"Authorization: Bearer $EIX_TOKEN\"".to_string(),
            ];
            if endpoint.method != "GET" && endpoint.method != "DELETE" {
                // Path placeholders are already in the URL; repeating them in
                // the body would send a literal `"session_id": "string"`.
                let mut body = params_example.clone();
                if let Some(fields) = body.as_object_mut() {
                    fields.retain(|key, _| !endpoint.path.contains(&format!("{{{key}}}")));
                }
                if !body.as_object().is_some_and(serde_json::Map::is_empty) {
                    lines.push("  -H 'content-type: application/json'".to_string());
                    lines.push(format!(
                        "  -d '{}'",
                        serde_json::to_string(&body).unwrap_or_default()
                    ));
                }
            }
            out.push_str(&lines.join(" \\\n"));
            out.push('\n');
            out.push_str("```\n\n");
        }
    }
    out
}

/// `GET /api/v1/methods`: the inventory. Summaries only, so the answer stays
/// small even though it covers every method.
pub fn list(prefix: Option<&str>) -> Value {
    let all = specs();
    let filtered: Vec<&MethodSpec> = all
        .iter()
        .filter(|spec| prefix.is_none_or(|prefix| spec.name.starts_with(prefix)))
        .collect();
    let methods: Vec<Value> = filtered
        .iter()
        .map(|spec| {
            json!({
                "name": spec.name,
                "group": spec.group,
                "summary": spec.summary,
                "scope": spec.scope,
                "mutating": spec.mutating,
                "documented": spec.documented,
                "rest": spec.rest,
            })
        })
        .collect();
    let documented = filtered.iter().filter(|spec| spec.documented).count();
    json!({
        "count": methods.len(),
        "documented": documented,
        "methods": methods,
        "rest": rest_routes(&all),
        "detail": "/api/v1/methods/{method} returns params and result schemas plus a callable example",
        "rpc": "POST /rpc with {\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"<name>\",\"params\":{...}}",
    })
}

/// `GET /api/v1/methods/{method}`: one method in full.
pub fn detail(name: &str) -> Option<Value> {
    let spec = specs().into_iter().find(|spec| spec.name == name)?;
    let params_example = sample(&spec.params);
    let mut rpc_body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": spec.name,
        "params": params_example,
    });
    if spec
        .params
        .get("properties")
        .and_then(Value::as_object)
        .is_some_and(|p| p.is_empty())
    {
        rpc_body["params"] = json!({});
    }
    let mut value = json!({
        "name": spec.name,
        "group": spec.group,
        "summary": spec.summary,
        "scope": spec.scope,
        "mutating": spec.mutating,
        "documented": spec.documented,
        "rest": spec.rest,
        "rpc": {
            "transport": "POST /rpc (JSON-RPC 2.0) or a newline-delimited request on the TCP port",
            "body": rpc_body,
        },
        "errors": [
            { "code": "invalid_params", "status": 400 },
            { "code": "not_found", "status": 404 },
            { "code": "busy", "status": 409 },
            { "code": "forbidden", "status": 403, "detail": "token scope below this method's scope" }
        ],
        "source": spec.source,
    });
    if spec.documented {
        value["params_schema"] = spec.params.clone();
        value["result_schema"] = spec.result.clone();
    } else {
        value["params_schema"] = Value::Null;
        value["result_schema"] = Value::Null;
        value["hint"] = json!("Payload is defined by the owning subsystem; see `source`.");
    }
    if let Some(endpoint) = spec.rest.first() {
        let mut curl = format!(
            "curl -s -X {} http://127.0.0.1:7421{} -H \"Authorization: Bearer $EIX_TOKEN\"",
            endpoint.method, endpoint.path
        );
        if endpoint.method != "GET" && endpoint.method != "DELETE" {
            curl.push_str(&format!(
                " -H 'content-type: application/json' -d '{}'",
                params_example
            ));
        }
        value["rest_example"] = json!(curl);
    }
    Some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_entry_is_a_real_dispatch_arm() {
        let source = include_str!("server/dispatch.rs");
        // Only the dispatch body counts: other matches in this file reuse the
        // same names (`apply_patch`, `exec_command`) for unrelated purposes.
        let body = source
            .split_once("async fn dispatch(")
            .expect("dispatch fn")
            .1
            .split_once("other => Err(rpc(\"method_not_found\"")
            .expect("dispatch tail")
            .0;
        // Top-level arms sit at one indentation level; nested ones such as
        // `"loop" | "once"` are deeper, so the indent filters them out. Arms are
        // split on `=>` rather than matched by suffix because most bodies start
        // on the same line (`"ping" => Ok(...)`).
        let mut arms: Vec<&str> = body
            .lines()
            .filter_map(|line| line.strip_prefix("            "))
            .filter(|arm| arm.starts_with('"'))
            .filter_map(|arm| arm.split_once("=>").map(|(names, _)| names))
            .flat_map(|names| names.split('|'))
            .filter_map(|name| name.trim().strip_prefix('"')?.strip_suffix('"'))
            .collect();
        arms.sort_unstable();
        arms.dedup();

        let mut catalog: Vec<&str> = specs().iter().map(|spec| spec.name).collect();
        catalog.sort_unstable();

        let missing: Vec<_> = arms.iter().filter(|arm| !catalog.contains(arm)).collect();
        assert!(
            missing.is_empty(),
            "dispatch arms missing from catalog: {missing:?}"
        );
        let stale: Vec<_> = catalog.iter().filter(|name| !arms.contains(name)).collect();
        assert!(
            stale.is_empty(),
            "catalog names with no dispatch arm: {stale:?}"
        );
        assert_eq!(arms.len(), 112, "dispatch grew or shrank: {}", arms.len());
    }

    #[test]
    fn documented_entries_carry_both_schemas() {
        let all = specs();
        let documented: Vec<_> = all.iter().filter(|spec| spec.documented).collect();
        assert!(
            documented.len() > 70,
            "only {} documented",
            documented.len()
        );
        for spec in documented {
            assert_eq!(
                spec.params["type"], "object",
                "{} has no params schema",
                spec.name
            );
            assert_eq!(
                spec.result["type"], "object",
                "{} has no result schema",
                spec.name
            );
            let example = sample(&spec.params);
            assert!(example.is_object(), "{} sample is not an object", spec.name);
        }
    }

    #[test]
    fn names_are_unique_and_grouped() {
        let all = specs();
        let mut names: Vec<_> = all.iter().map(|spec| spec.name).collect();
        let total = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), total, "duplicate method names");
        assert!(total >= 95, "catalog lost methods: {total}");
        for spec in all {
            assert!(
                spec.name.starts_with(spec.group),
                "{} group mismatch",
                spec.name
            );
        }
    }

    #[test]
    fn detail_fills_in_the_missing_parts() {
        let spec = detail("prompt.submit").expect("known method");
        assert_eq!(spec["name"], "prompt.submit");
        assert_eq!(spec["params_schema"]["type"], "object");
        // Required fields make it into the example body.
        assert!(spec["rpc"]["body"]["params"]["text"].is_string());
        assert!(spec["rpc"]["body"]["params"]["session_id"].is_string());
        assert!(spec["rest_example"].as_str().unwrap().contains("POST"));
        // An all-optional method still gets a callable empty body.
        let optional = detail("session.create").expect("known method");
        assert_eq!(optional["rpc"]["body"]["params"], json!({}));
        assert!(detail("nope").is_none());
        let opaque = detail("asr.start").expect("known method");
        assert_eq!(opaque["documented"], false);
        assert_eq!(opaque["params_schema"], Value::Null);
    }

    #[test]
    fn list_can_filter_by_prefix() {
        let all = list(None);
        let sessions = list(Some("session."));
        assert!(sessions["count"].as_u64().unwrap() < all["count"].as_u64().unwrap());
        for method in sessions["methods"].as_array().unwrap() {
            assert!(method["name"].as_str().unwrap().starts_with("session."));
        }
        // The route table is global, not filtered: callers still need the map.
        assert!(all["rest"].as_array().unwrap().len() > 10);
    }

    /// The published page is generated from these schemas. Set `EIX_REGEN_DOCS=1`
    /// to rewrite the section instead of failing, then commit the result.
    #[test]
    fn method_reference_matches_the_published_page() {
        const DOC: &str = include_str!("../../../docs/api-reference.md");
        const START: &str = "## Method reference";
        const END: &str = "## Notifications";
        // A Windows checkout may keep CRLF in the checked-in document.
        let doc = DOC.replace("\r\n", "\n");
        let start = doc.find(START).expect("method reference heading");
        let end = doc.find(END).expect("notifications heading");
        let published = &doc[start..end];
        let generated = method_reference_markdown();

        if std::env::var("EIX_REGEN_DOCS").is_ok_and(|value| value == "1") {
            let updated = format!("{}{}{}", &doc[..start], generated, &doc[end..]);
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../docs/api-reference.md");
            std::fs::write(&path, updated).expect("write docs");
            return;
        }
        assert_eq!(
            published, generated,
            "docs/api-reference.md is stale; run `EIX_REGEN_DOCS=1 cargo test -p eixd --lib api_catalog`"
        );
    }
}
