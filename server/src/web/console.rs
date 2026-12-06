use salvo::{
    http::{Method, StatusCode},
    prelude::*,
    writing::Scribe,
};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::json;
use subtle::ConstantTimeEq;
use uuid::Uuid;

use super::app_state;
use crate::{
    domain::{
        governance::{CurateMemory, GovernanceError, MergeTopics, TopicMergeResult},
        project_tree::{ProjectStats, ProjectTree},
        PromptMemory, PromptRun, PromptRunTag,
    },
    storage::{
        PromptRunReadQuery, PromptRunTagReadQuery, TimelineReadQuery, TimelineReadResult,
        TimelineReadStoreExt,
    },
};

pub(super) fn api_router() -> Router {
    Router::with_path("api/v1")
        .hoop(guard_write)
        .push(Router::with_path("projects").get(projects))
        .push(Router::with_path("projects/{project}/tree").get(tree))
        .push(Router::with_path("runs/{run_id}").get(run_detail))
        .push(Router::with_path("memories/{memory_id}/curate").post(curate))
        .push(Router::with_path("topics/merge").post(merge))
}

#[handler]
pub(super) async fn index(res: &mut Response) {
    res.render(Text::Html(include_str!("ui/index.html")));
}
#[handler]
pub(super) async fn css(res: &mut Response) {
    res.render(Text::Css(include_str!("ui/style.css")));
}
#[handler]
pub(super) async fn js(res: &mut Response) {
    res.render(Text::Js(include_str!("ui/app.js")));
}

pub(crate) fn admin_authorized(req: &Request, token: Option<&str>) -> bool {
    let Some(token) = token.filter(|t| !t.is_empty()) else {
        return true;
    };
    let header = |name| {
        req.headers()
            .get::<&str>(name)
            .and_then(|v| v.to_str().ok())
    };
    let bearer = header("authorization")
        .and_then(|v| v.split_once(' '))
        .filter(|(s, _)| s.eq_ignore_ascii_case("bearer"))
        .map(|(_, v)| v);
    [bearer, header("x-admin-token")]
        .into_iter()
        .flatten()
        .any(|value| bool::from(value.as_bytes().ct_eq(token.as_bytes())))
}

#[handler]
async fn guard_write(
    req: &mut Request,
    depot: &mut Depot,
    res: &mut Response,
    ctrl: &mut FlowCtrl,
) {
    if !matches!(*req.method(), Method::GET | Method::HEAD) {
        match app_state(depot) {
            Ok(state) if state.config.mcp_read_only => {
                ApiError(
                    StatusCode::FORBIDDEN,
                    "MCP_READ_ONLY=true: management writes are disabled".into(),
                )
                .render(res);
                ctrl.skip_rest();
                return;
            }
            Ok(state) if admin_authorized(req, state.config.admin_token.as_deref()) => {}
            Ok(_) => {
                ApiError(StatusCode::UNAUTHORIZED, "管理口令无效".into()).render(res);
                ctrl.skip_rest();
                return;
            }
            Err(e) => {
                ApiError::from(e).render(res);
                ctrl.skip_rest();
                return;
            }
        }
    }
    ctrl.call_next(req, depot, res).await;
}

struct ApiError(StatusCode, String);
type ApiResult<T> = Result<Json<T>, ApiError>;

#[derive(Serialize)]
struct ProjectsResponse {
    projects: Vec<ProjectStats>,
}
#[derive(Serialize)]
struct RunResponse {
    run: PromptRun,
    tags: Vec<PromptRunTag>,
}
#[derive(Serialize)]
struct CurateResponse {
    memory: PromptMemory,
}

impl From<anyhow::Error> for ApiError {
    fn from(error: anyhow::Error) -> Self {
        match error.downcast_ref::<GovernanceError>() {
            Some(GovernanceError::Invalid(s)) => Self(StatusCode::BAD_REQUEST, s.clone()),
            Some(GovernanceError::Missing(s)) => Self(StatusCode::NOT_FOUND, s.clone()),
            None => {
                tracing::error!(%error, "console request failed");
                Self(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "读取或保存数据失败".into(),
                )
            }
        }
    }
}
impl Scribe for ApiError {
    fn render(self, res: &mut Response) {
        res.status_code(self.0);
        res.render(Json(json!({"error":self.1})));
    }
}

fn path_id(req: &Request, name: &str) -> Result<Uuid, ApiError> {
    req.param::<Uuid>(name)
        .ok_or_else(|| ApiError(StatusCode::BAD_REQUEST, format!("{name} 必须是 UUID")))
}

async fn body<T: DeserializeOwned>(req: &mut Request) -> Result<T, ApiError> {
    req.parse_json()
        .await
        .map_err(|e| ApiError(StatusCode::BAD_REQUEST, format!("无效 JSON 参数 ({e})")))
}

#[handler]
async fn projects(depot: &mut Depot) -> ApiResult<ProjectsResponse> {
    match app_state(depot)?
        .timeline_reader
        .query(TimelineReadQuery::ProjectStats)
        .await?
    {
        TimelineReadResult::ProjectStats(rows) => Ok(Json(ProjectsResponse { projects: rows })),
        _ => Err(anyhow::anyhow!("unexpected project stats result").into()),
    }
}

#[handler]
async fn tree(req: &mut Request, depot: &mut Depot) -> ApiResult<ProjectTree> {
    let project = req.param::<String>("project").unwrap_or_default();
    let include_inactive = req
        .query::<String>("include_inactive")
        .as_deref()
        .unwrap_or("false")
        .parse()
        .map_err(|_| {
            ApiError(
                StatusCode::BAD_REQUEST,
                "include_inactive 必须是 true 或 false".into(),
            )
        })?;
    let q = req.query("q").unwrap_or_default();
    match app_state(depot)?
        .timeline_reader
        .query(TimelineReadQuery::ProjectTree {
            project,
            include_inactive,
            q,
        })
        .await?
    {
        TimelineReadResult::ProjectTree(view) => Ok(Json(view)),
        _ => Err(anyhow::anyhow!("unexpected project tree result").into()),
    }
}

#[handler]
async fn run_detail(req: &mut Request, depot: &mut Depot) -> ApiResult<RunResponse> {
    let id = path_id(req, "run_id")?.to_string();
    let state = app_state(depot)?;
    let run = state
        .timeline_reader
        .fetch(PromptRunReadQuery::by_id(&id))
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "运行记录不存在".into()))?;
    let tags = state
        .timeline_reader
        .fetch(PromptRunTagReadQuery::all_by_prompt_run(id))
        .await?;
    Ok(Json(RunResponse { run, tags }))
}

#[handler]
async fn curate(req: &mut Request, depot: &mut Depot) -> ApiResult<CurateResponse> {
    let id = path_id(req, "memory_id")?;
    let patch: CurateMemory = body(req).await?;
    let memory = app_state(depot)?
        .memory_service
        .curate_prompt_memory(id, patch)
        .await?;
    Ok(Json(CurateResponse { memory }))
}

#[handler]
async fn merge(req: &mut Request, depot: &mut Depot) -> ApiResult<TopicMergeResult> {
    let request: MergeTopics = body(req).await?;
    let result = app_state(depot)?
        .memory_service
        .merge_topics(request)
        .await?;
    Ok(Json(result))
}
