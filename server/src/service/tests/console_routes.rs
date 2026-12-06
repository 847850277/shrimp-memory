use super::{
    governance::{app, fixture, uid, PROJECT},
    *,
};
use salvo::{
    conn::SocketAddr,
    http::{uri::Scheme, Method, ResBody, StatusCode},
    Request, Service,
};
use serde_json::Value;

pub(super) struct Routes(Service);
impl Routes {
    pub(super) fn with_state(state: Arc<crate::web::AppState>) -> Self {
        Self(Service::new(crate::web::build_router(state)))
    }
    fn new(store: &Arc<RecordingTimelineStore>, token: Option<&str>) -> Self {
        Self::with_state(app(store, token))
    }

    pub(super) async fn send(
        &self,
        method: Method,
        path: &str,
        data: Option<Value>,
        headers: &[(&str, &str)],
    ) -> (StatusCode, String, String) {
        let mut req = Request::new();
        *req.method_mut() = method;
        req.set_uri(path.parse().unwrap());
        if let Some(data) = data {
            req.headers_mut()
                .insert("content-type", "application/json".parse().unwrap());
            req.replace_body(data.to_string().into());
        }
        for &(name, value) in headers {
            req.headers_mut().insert(
                salvo::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                value.parse().unwrap(),
            );
        }
        let mut response = self
            .0
            .hyper_handler(
                SocketAddr::Unknown,
                SocketAddr::Unknown,
                Scheme::HTTP,
                None,
                None,
            )
            .handle(req)
            .await;
        let text = match response.take_body() {
            ResBody::Once(bytes) => String::from_utf8(bytes.to_vec()).unwrap(),
            ResBody::None => String::new(),
            other => panic!("unexpected response body {other:?}"),
        };
        (
            response.status_code.unwrap_or(StatusCode::OK),
            response
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .into(),
            text,
        )
    }

    pub(super) async fn json(
        &self,
        method: Method,
        path: &str,
        data: Option<Value>,
        headers: &[(&str, &str)],
        expected: StatusCode,
    ) -> Value {
        let (status, _, text) = self.send(method, path, data, headers).await;
        assert_eq!(status, expected, "{path} {text}");
        serde_json::from_str(&text).unwrap()
    }

    pub(super) async fn rpc(
        &self,
        method: &str,
        params: Value,
        headers: &[(&str, &str)],
        status: StatusCode,
    ) -> Value {
        self.json(
            Method::POST,
            "/mcp",
            Some(json!({"jsonrpc":"2.0","id":1,"method":method,"params":params})),
            headers,
            status,
        )
        .await
    }
}

#[tokio::test]
async fn console_routes_embed_assets_and_return_complete_searchable_evidence() {
    let store = fixture();
    let routes = Routes::new(&store, Some("test-console"));
    for (path, mime, needle) in [
        ("/", "text/html", "./app.js"),
        ("/ui", "text/html", "./style.css"),
        ("/ui/style.css", "text/css", "body"),
        ("/ui/app.js", "text/javascript", "sessionStorage"),
    ] {
        let (status, kind, text) = routes.send(Method::GET, path, None, &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert!(kind.starts_with(mime));
        assert!(text.contains(needle));
    }
    let projects = routes
        .json(Method::GET, "/api/v1/projects", None, &[], StatusCode::OK)
        .await;
    let project = projects["projects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["project"] == PROJECT)
        .unwrap();
    assert_eq!(
        project,
        &json!({"project":PROJECT,"topic_count":2,"active_memory_count":3,"total_runs":2,"pending_runs":1})
    );
    let path = format!("/api/v1/projects/{PROJECT}/tree");
    let tree = routes
        .json(Method::GET, &path, None, &[], StatusCode::OK)
        .await;
    let topic = tree["topics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["topic_key"] == "transport")
        .unwrap();
    let vs = topic["memories"].as_array().unwrap();
    assert_eq!(vs.len(), 2);
    assert!(vs
        .iter()
        .all(|v| v["revision_no"].is_number() && v["prompt"].is_string()));
    for v in vs {
        let sources = v["sources"].as_array().unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0]["id"], json!(uid(10)));
        assert_eq!(sources[0]["outcome"], "success");
        assert_eq!(sources[0]["summary"], "证据摘要");
        assert!(sources[0]["created_at"].is_string());
        assert!(sources[0].get("response_text").is_none());
    }
    assert!(!tree.to_string().contains("knowledge_series"));
    assert!(!tree.to_string().contains("obsolete"));
    let historical = routes
        .json(
            Method::GET,
            &format!("{path}?include_inactive=true&q=obsolete"),
            None,
            &[],
            StatusCode::OK,
        )
        .await;
    let versions = &historical["topics"][0]["memories"];
    assert_eq!(versions[0]["status"], "deprecated");
    assert!(versions[0].get("relation_type").is_none());
    let empty = routes
        .json(
            Method::GET,
            &format!("{path}?q=nevershouldmatch"),
            None,
            &[],
            StatusCode::OK,
        )
        .await;
    assert_eq!(empty["topics"], json!([]));
    routes
        .json(
            Method::GET,
            &format!("{path}?include_inactive=oops"),
            None,
            &[],
            StatusCode::BAD_REQUEST,
        )
        .await;
    {
        let mut s = store.state.lock().unwrap();
        for n in 100..310 {
            let m = sample_prompt_memory(uid(n), "project/demo/legacy", "legacy", "旧版记忆");
            s.saved_prompt_memories.push(m);
            let mut tag = s.saved_tags[0].clone();
            tag.id = uid(1000 + n);
            tag.tag_value = n.to_string();
            s.saved_tags.push(tag);
        }
    }
    let all = routes
        .json(Method::GET, &path, None, &[], StatusCode::OK)
        .await;
    let legacy = all["topics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["topic_key"] == "unclassified")
        .unwrap();
    assert_eq!(legacy["memories"].as_array().unwrap().len(), 210);
    let evidence = routes
        .json(
            Method::GET,
            &format!("/api/v1/runs/{}", uid(10)),
            None,
            &[],
            StatusCode::OK,
        )
        .await;
    assert_eq!(evidence["run"]["request_text"], "完整请求");
    assert_eq!(evidence["run"]["response_text"], "完整响应");
    assert_eq!(evidence["tags"].as_array().unwrap().len(), 211);
    routes
        .json(
            Method::GET,
            &format!("/api/v1/runs/{}", uid(30)),
            None,
            &[],
            StatusCode::NOT_FOUND,
        )
        .await;
    routes
        .json(
            Method::GET,
            "/api/v1/runs/bad-id",
            None,
            &[],
            StatusCode::BAD_REQUEST,
        )
        .await;
}

#[tokio::test]
async fn writes_require_configured_token_and_share_governance_with_mcp() {
    let store = fixture();
    let protected = Routes::new(&store, Some("test-console"));
    let open = Routes::new(&store, None);
    let path = format!("/api/v1/memories/{}/curate", uid(2));
    let patch = json!({"status":"deprecated","remark":"核验中"});
    let merge = json!({"project":PROJECT,"source_topic_keys":["client","transport"],"target_topic_key":"shared"});
    for (url, data) in [(path.as_str(), &patch), ("/api/v1/topics/merge", &merge)] {
        for h in [
            vec![],
            vec![("authorization", "Basic test-console")],
            vec![("x-admin-token", "wrong")],
        ] {
            protected
                .json(
                    Method::POST,
                    url,
                    Some(data.clone()),
                    &h,
                    StatusCode::UNAUTHORIZED,
                )
                .await;
        }
    }
    let change = protected
        .json(
            Method::POST,
            &path,
            Some(patch),
            &[("authorization", "Bearer test-console")],
            StatusCode::OK,
        )
        .await;
    assert!(change["memory"]["invalid_at"].is_string());
    assert_eq!(change["memory"]["remark"], "核验中");
    let restored = open
        .json(
            Method::POST,
            &path,
            Some(json!({"status":"active"})),
            &[],
            StatusCode::OK,
        )
        .await;
    assert_eq!(restored["memory"]["invalid_at"], Value::Null);
    protected
        .json(
            Method::POST,
            &path,
            Some(json!({"status":"invalid"})),
            &[("x-admin-token", "test-console")],
            StatusCode::BAD_REQUEST,
        )
        .await;
    let allowed = [("x-admin-token", "test-console")];
    let unknown=protected.json(Method::POST,"/api/v1/topics/merge",Some(json!({"project":PROJECT,"source_topic_keys":["missing"],"target_topic_key":"unused"})),&allowed,StatusCode::NOT_FOUND).await;
    assert!(unknown["error"].is_string());
    let update = json!({"name":"memory_curate_prompt_memory","arguments":{"prompt_memory_id":uid(2),"remark":"人工确认"}});
    protected
        .rpc("tools/call", update.clone(), &[], StatusCode::UNAUTHORIZED)
        .await;
    let result = protected
        .rpc("tools/call", update, &allowed, StatusCode::OK)
        .await;
    assert_eq!(
        result["result"]["structuredContent"]["memory"]["remark"],
        "人工确认"
    );
    let merge_call = json!({"name":"memory_merge_topics","arguments":merge});
    protected
        .rpc(
            "tools/call",
            merge_call.clone(),
            &[],
            StatusCode::UNAUTHORIZED,
        )
        .await;
    let first = protected
        .json(
            Method::POST,
            "/api/v1/topics/merge",
            Some(merge),
            &allowed,
            StatusCode::OK,
        )
        .await;
    assert_eq!(first["moved_memories"], 4);
    let repeat = protected
        .rpc("tools/call", merge_call, &allowed, StatusCode::OK)
        .await;
    assert_eq!(repeat["result"]["structuredContent"]["moved_memories"], 0);
    for (history, total) in [("false", 1), ("true", 3)] {
        let view = protected
            .json(
                Method::GET,
                &format!("/api/v1/projects/{PROJECT}/tree?include_inactive={history}"),
                None,
                &[],
                StatusCode::OK,
            )
            .await;
        assert_eq!(view["topics"].as_array().unwrap().len(), total);
    }
}

#[tokio::test]
async fn original_mcp_transport_and_tools_keep_their_contract_with_admin_enabled() {
    let routes = Routes::new(&fixture(), Some("test-console"));
    assert_eq!(
        routes.send(Method::GET, "/mcp", None, &[]).await.0,
        StatusCode::METHOD_NOT_ALLOWED
    );
    assert_eq!(
        routes.send(Method::DELETE, "/mcp", None, &[]).await.0,
        StatusCode::NO_CONTENT
    );
    let init=routes.rpc("initialize",json!({"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"mock","version":"1"}}),&[],StatusCode::OK).await;
    assert!(init["result"]["serverInfo"].is_object());
    let tools = routes
        .rpc("tools/list", json!({}), &[], StatusCode::OK)
        .await;
    let definitions = tools["result"]["tools"].as_array().unwrap();
    assert_eq!(definitions.len(), 12);
    for name in ["memory_curate_prompt_memory", "memory_merge_topics"] {
        let def = definitions.iter().find(|d| d["name"] == name).unwrap();
        assert_eq!(def["annotations"]["readOnlyHint"], false);
        assert_eq!(def["annotations"]["idempotentHint"], true);
        assert_eq!(def["annotations"]["destructiveHint"], true);
    }
    let context = routes
        .rpc(
            "tools/call",
            json!({"name":"memory_get_current_project_context","arguments":{"project":PROJECT}}),
            &[],
            StatusCode::OK,
        )
        .await;
    assert_eq!(context["result"]["structuredContent"]["ok"], true);
    let written=routes.rpc("tools/call",json!({"name":"memory_record_prompt_run","arguments":{"project":PROJECT,"source":"test","request_text":"new run"}}),&[],StatusCode::OK).await;
    assert_eq!(
        written["result"]["structuredContent"]["prompt_run"]["request_text"],
        "new run"
    );
    let n = routes
        .send(
            Method::POST,
            "/mcp",
            Some(json!({"jsonrpc":"2.0","method":"notifications/initialized"})),
            &[],
        )
        .await;
    assert_eq!(n.0, StatusCode::ACCEPTED);
    routes
        .rpc(
            "ping",
            json!({}),
            &[("MCP-Protocol-Version", "invalid")],
            StatusCode::BAD_REQUEST,
        )
        .await;
}

#[tokio::test]
async fn retired_memory_qualifiers_are_absent_and_rejected_by_both_transports() {
    let routes = Routes::new(&fixture(), Some("test-console"));
    let auth = [("x-admin-token", "test-console")];
    let tools = routes
        .rpc("tools/list", json!({}), &[], StatusCode::OK)
        .await;
    let definition = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["name"] == "memory_curate_prompt_memory")
        .unwrap();
    for field in ["environment", "fact_time", "verification_status"] {
        assert!(definition["inputSchema"]["properties"].get(field).is_none());
        let mut patch = json!({"remark":"must not be applied"});
        patch[field] = json!("legacy value");
        routes
            .json(
                Method::POST,
                &format!("/api/v1/memories/{}/curate", uid(1)),
                Some(patch.clone()),
                &auth,
                StatusCode::BAD_REQUEST,
            )
            .await;
        patch["prompt_memory_id"] = json!(uid(1));
        let reply = routes
            .rpc(
                "tools/call",
                json!({"name":"memory_curate_prompt_memory","arguments":patch}),
                &auth,
                StatusCode::OK,
            )
            .await;
        assert!(
            reply.get("error").is_some() || reply["result"]["isError"] == true,
            "retired field accepted: {reply}"
        );
    }
}
