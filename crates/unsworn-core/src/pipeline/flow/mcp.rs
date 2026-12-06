//! The MCP endpoint: reading JSON-RPC requests, per-tool policies, and
//! either answering them (tools as handlers) or forwarding them to a
//! proxied MCP server.
//!
//! The `[mcp]` policies that don't depend on the body (origin, IP rules,
//! auth) already ran in `prepare`. Everything else needs the message: the
//! `[mcp]` rate limit runs once its headers are checked, and a call to a
//! configured tool then gets the tool's own policies. See `docs/mcp.md`.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::{HeaderMap, StatusCode};
use serde_json::{Map, Value, json};
use unsworn_proto::{Phase, Request as ProtoRequest};

use super::{Ctx, Prepared, Resp, empty_response, json_response, problem, run_befores};
use crate::config::{OrOff, ResponseValidation};
use crate::mcp::rpc::{self, Headers, Message, RpcError};
use crate::mcp::{McpEndpoint, McpTool};
use crate::pipeline::host::{Body, CallError, Host, ProxyRequest, Reply, Rule, Step};
use crate::pipeline::{header_map, query_pairs, retry_secs, unmet};
use crate::policy::{AuthReq, Effective};
use crate::project::{Project, Proxy};
use crate::store::RateLimit;

/// The time a request to the endpoint may take: the longest of the
/// endpoint's timeout and every tool's.
pub(super) fn longest_timeout(project: &Project, eff: &Effective) -> Duration {
    project
        .mcp
        .iter()
        .flat_map(|m| &m.tools)
        .map(|t| project.tool_effective(t).timeout)
        .fold(eff.timeout, Duration::max)
}

/// Handles one request to the MCP endpoint.
pub(super) async fn serve<H: Host>(
    ctx: &Ctx<'_, H>,
    eff: &Effective,
    prepared: Prepared<H>,
) -> Resp<H> {
    let project = ctx.project;
    let Some(mcp) = project.mcp.as_ref() else {
        return problem(StatusCode::INTERNAL_SERVER_ERROR, "no [mcp] endpoint");
    };
    let Prepared {
        parts,
        body_bytes,
        context,
        claims,
        ..
    } = prepared;
    let body = body_bytes.unwrap_or_default();
    let headers = Headers::from_http(&parts.headers);
    let msg = match rpc::read(&body, &headers) {
        Ok(m) => m,
        Err(r) => return rpc_error(r.id.as_ref(), &r.error),
    };
    let call = msg
        .tool_call()
        .and_then(|(name, args)| Some((mcp.tool(name)?, args)));
    if let Some((tool, args)) = &call
        && let Err(e) = rpc::check_param_headers_mode(tool, args, &headers, msg.is_strict())
    {
        return rpc_error(msg.id.as_ref(), &e);
    }
    let trusted = rpc::trusted_headers(&parts.headers, call.as_ref().map(|(t, _)| *t));

    if let Some(limit) = &eff.rate_limit
        && let Err(resp) = ctx.counted(ctx.rate_limit(limit, &trusted, claims.as_ref()).await)
    {
        return resp;
    }

    let call = call.map(|(tool, args)| ToolCall {
        mcp,
        tool,
        args,
        msg: &msg,
        trusted,
    });
    match mcp.proxy.clone() {
        Some(upstream) => proxied(ctx, eff, upstream, call, parts, body, context, claims).await,
        None => hosted(ctx, mcp, &msg, call, parts, context, claims).await,
    }
}

/// Forwards a request to the MCP server behind the proxy, after a
/// configured tool's own policies.
#[allow(clippy::too_many_arguments)]
async fn proxied<H: Host>(
    ctx: &Ctx<'_, H>,
    eff: &Effective,
    upstream: Arc<Proxy>,
    call: Option<ToolCall<'_>>,
    parts: http::request::Parts,
    body: Bytes,
    context: Map<String, Value>,
    claims: Option<Map<String, Value>>,
) -> Resp<H> {
    let Some(call) = call else {
        let deadline = ctx.deadline(eff.timeout);
        let forward = forward(ctx, upstream, parts, body, context, deadline);
        return match ctx.host.timeout(eff.timeout, forward).await {
            Some(resp) => resp,
            None => ctx.rejected(
                Rule::Timeout,
                problem(
                    StatusCode::GATEWAY_TIMEOUT,
                    format!(
                        "the request took longer than {}s",
                        eff.timeout.as_secs_f64()
                    ),
                ),
            ),
        };
    };
    let checked = match call.check(ctx, &parts, context, claims).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let timeout = checked.timeout;
    match ctx
        .host
        .timeout(
            timeout,
            forward(
                ctx,
                upstream,
                parts,
                body,
                checked.context,
                ctx.deadline(timeout),
            ),
        )
        .await
    {
        Some(resp) => resp,
        None => ctx.rejected(Rule::Timeout, call.error(timed_out(timeout))),
    }
}

/// Answers a request itself: Unsworn is the MCP server, and each tool is a
/// handler.
async fn hosted<H: Host>(
    ctx: &Ctx<'_, H>,
    mcp: &McpEndpoint,
    msg: &Message,
    call: Option<ToolCall<'_>>,
    parts: http::request::Parts,
    context: Map<String, Value>,
    claims: Option<Map<String, Value>>,
) -> Resp<H> {
    let Some(id) = &msg.id else {
        // Client notifications (e.g. `notifications/initialized`) get 202 Accepted.
        return empty_response(StatusCode::ACCEPTED);
    };
    let strict = msg.is_strict();
    let ok = |result| {
        let body = if strict {
            rpc::result(id, result, Some(&mcp.server))
        } else {
            rpc::legacy_result(id, result)
        };
        json_response(StatusCode::OK, &body)
    };
    let rpc_err = |err: RpcError| {
        // Streamable HTTP 2025-xx clients treat HTTP 404 as session expiry,
        // so method-level JSON-RPC errors return HTTP 200 in legacy mode.
        let err = if strict {
            err
        } else {
            RpcError { status: 200, ..err }
        };
        rpc_error(Some(id), &err)
    };
    match msg.method.as_str() {
        "initialize" if !strict => {
            let version = msg
                .protocol_version
                .as_deref()
                .unwrap_or(crate::mcp::LATEST_LEGACY_VERSION);
            ok(rpc::initialize(mcp, version))
        }
        "ping" if !strict => ok(Map::new()),
        "server/discover" => ok(rpc::discover(mcp)),
        "tools/list" => {
            if msg.params.get("cursor").is_some_and(|v| !v.is_null()) {
                // The whole list fits in one page, so no cursor is valid.
                return rpc_err(RpcError::invalid_params("unknown cursor"));
            }
            let visible = visible_tools(ctx, mcp, &parts).await;
            let list = if strict {
                rpc::list_tools(mcp, |t| visible.contains(&t.name))
            } else {
                rpc::legacy_list_tools(mcp, |t| visible.contains(&t.name))
            };
            ok(list)
        }
        "tools/call" => match call {
            Some(call) => match call.check(ctx, &parts, context, claims).await {
                Ok(checked) => call.run(ctx, checked).await,
                Err(resp) => resp,
            },
            None => {
                let name = msg.tool_call().map(|(n, _)| n).unwrap_or_default();
                rpc_err(RpcError::invalid_params(format!("unknown tool: {name}")))
            }
        },
        other => rpc_err(RpcError::method_not_found(other)),
    }
}

/// The names of the tools `tools/list` shows this caller: with
/// `list_tools = "permitted"`, only tools whose own `auth` the caller's
/// credentials satisfy.
async fn visible_tools<H: Host>(
    ctx: &Ctx<'_, H>,
    mcp: &McpEndpoint,
    parts: &http::request::Parts,
) -> Vec<String> {
    if !rpc::list_varies_by_caller(mcp) {
        return mcp.tools.iter().map(|t| t.name.clone()).collect();
    }
    let query = query_pairs(parts.uri.query());
    // Tools often share an `auth`; check each distinct one once.
    let mut verdicts: Vec<(AuthReq, bool)> = Vec::new();
    let mut out = Vec::new();
    for tool in &mcp.tools {
        let allowed = match &tool.own.auth {
            None => true,
            Some(auth) => match verdicts.iter().find(|(a, _)| a == auth) {
                Some((_, v)) => *v,
                None => {
                    let eff = ctx.project.tool_effective(tool);
                    let v = ctx
                        .authenticate(&parts.headers, &eff, &query, None)
                        .await
                        .is_ok();
                    verdicts.push((auth.clone(), v));
                    v
                }
            },
        };
        if allowed {
            out.push(tool.name.clone());
        }
    }
    out
}

fn timed_out(timeout: Duration) -> String {
    format!("The tool didn't finish within {}s.", timeout.as_secs_f64())
}

/// What a call needs once the tool's policies have passed.
struct Checked {
    timeout: Duration,
    /// Auth claims, `mcp`, and whatever `before` handlers added.
    context: Map<String, Value>,
    template: ProtoRequest,
}

/// A `tools/call` for a tool in `[mcp]`.
struct ToolCall<'a> {
    mcp: &'a McpEndpoint,
    tool: &'a McpTool,
    args: Value,
    msg: &'a Message,
    /// The request headers, without `Mcp-Param-*` headers that weren't
    /// checked against the arguments.
    trusted: HeaderMap,
}

impl ToolCall<'_> {
    /// Applies the tool's own policies. Returns what the call needs, or the
    /// response that ends it.
    async fn check<H: Host>(
        &self,
        ctx: &Ctx<'_, H>,
        parts: &http::request::Parts,
        mut context: Map<String, Value>,
        mut claims: Option<Map<String, Value>>,
    ) -> Result<Checked, Resp<H>> {
        let tool = self.tool;
        let route = &ctx.project.routes[tool.route];
        // A route offered as a tool is called with the request its
        // arguments make, and gets that request's policies: the route's,
        // and those of an entry for the part of its paths the call is in.
        // A `[[mcp.tool]]` has its own, on top of the endpoint's, which
        // were applied to the request that carried the call.
        let bound = tool.binding.as_ref().map(|b| b.bind(&self.args));
        let eff = ctx
            .project
            .tool_effective_at(tool, bound.as_ref().map(|b| b.path.as_str()));
        let (needs_auth, limit) = match &bound {
            Some(_) => (
                matches!(eff.auth, AuthReq::AnyOf(_)),
                eff.rate_limit.as_ref(),
            ),
            None => (
                tool.own.auth.is_some(),
                match &tool.own.rate_limit {
                    Some(OrOff::On(limit)) => Some(limit),
                    _ => None,
                },
            ),
        };

        // A missing scope is an HTTP error, so clients can ask for more access.
        if needs_auth {
            let query = query_pairs(parts.uri.query());
            let (more, tool_claims) =
                match ctx.authenticate(&parts.headers, &eff, &query, None).await {
                    Ok(outcome) => outcome,
                    Err(resp) => {
                        // A call that fails the tool's `auth` still counts
                        // against its rate limit, by the client's address,
                        // unless it failed because a verifier is down.
                        if resp.status() != StatusCode::SERVICE_UNAVAILABLE
                            && let Some(limit) = limit
                            && let RateLimit::Limited { retry_after } =
                                ctx.rate_limit(limit, &self.trusted, None).await
                        {
                            return Err(ctx.rejected(
                                Rule::RateLimit,
                                super::problem_response(crate::pipeline::too_many_requests(
                                    retry_after,
                                )),
                            ));
                        }
                        return Err(ctx.rejected(Rule::Auth, resp));
                    }
                };
            if let Some(scheme) = super::auth_scheme(&more) {
                ctx.host.step(Step::Authenticated(scheme));
            }
            if let Some(auth) = more.get("auth") {
                context.insert("auth".into(), auth.clone());
            }
            if tool_claims.is_some() {
                claims = tool_claims;
            }
        }

        // The rest are reported to the model as tool errors.
        if let Some(limit) = limit {
            match ctx.rate_limit(limit, &self.trusted, claims.as_ref()).await {
                RateLimit::Allowed => {}
                RateLimit::Limited { retry_after } => {
                    return Err(self.rejected(
                        ctx,
                        Rule::RateLimit,
                        format!(
                            "Rate limit exceeded for {}. Try again in {} seconds.",
                            tool.name,
                            retry_secs(retry_after)
                        ),
                    ));
                }
                RateLimit::Unavailable => {
                    return Err(self.rejected(
                        ctx,
                        Rule::RateLimit,
                        "Rate limiting is unavailable, so the tool wasn't called. Try again later.",
                    ));
                }
            }
        }
        if let Some(rule) = &tool.input_rule
            && let Err(errors) = rule.check(&self.args, "arguments")
        {
            return Err(self.rejected(ctx, Rule::Validation, rpc::invalid_arguments(&errors)));
        }
        if let Some(b) = &tool.binding
            && let Err(errors) = b.check_path_args(&self.args)
        {
            return Err(self.rejected(ctx, Rule::Validation, rpc::invalid_arguments(&errors)));
        }
        let mut mcp = json!({ "tool": tool.name, "protocol_version": self.msg.protocol_version });
        if let Some(client) = &self.msg.client {
            mcp["client"] = client.clone();
        }
        context.insert("mcp".into(), mcp);
        let template = match (&tool.binding, bound) {
            // A route offered as a tool: its handler gets the same request a
            // REST client would send.
            (Some(b), Some(bound)) => ProtoRequest {
                route: route.path.clone(),
                method: b.method.clone(),
                path: bound.path,
                params: bound.params,
                query: bound.query,
                raw_query: bound.raw_query,
                headers: header_map(&self.trusted),
                json: bound.json.map(Into::into),
                ..Default::default()
            },
            _ => ProtoRequest {
                route: route.path.clone(),
                method: "POST".into(),
                path: parts.uri.path().to_string(),
                raw_query: parts.uri.query().map(String::from),
                headers: header_map(&self.trusted),
                json: Some(self.args.clone().into()),
                ..Default::default()
            },
        };
        // Enforce `require` rules for both route-bound tools (checked against
        // the bound request) and standalone `[[mcp.tool]]` definitions (whose
        // own `require` rules were not checked on the `[mcp]` endpoint).
        if !eff.require.is_empty()
            && let Some(rule) = unmet(
                &eff.require,
                &template.path,
                &query_pairs(template.raw_query.as_deref()),
                &self.trusted,
                claims.as_ref(),
            )
        {
            return Err(self.rejected(
                ctx,
                Rule::Require,
                format!(
                    "Not allowed: `{}` and `{}` have to be the same for this call.",
                    rule.left.describe(),
                    rule.right.describe()
                ),
            ));
        }
        if !eff.before.is_empty() {
            let deadline = ctx.deadline(eff.timeout);
            match run_befores(ctx, &eff, &template, None, context, deadline).await {
                Ok(c) => context = c,
                Err(resp) => return Err(self.error(rejection_text(ctx, resp).await)),
            }
        }
        Ok(Checked {
            timeout: eff.timeout,
            context,
            template,
        })
    }

    /// Calls the tool's handler and turns its reply into a tool result.
    async fn run<H: Host>(&self, ctx: &Ctx<'_, H>, checked: Checked) -> Resp<H> {
        let route = &ctx.project.routes[self.tool.route];
        let Some(handler) = route.handler() else {
            return self.error("The tool has no handler.");
        };
        let Checked {
            timeout,
            context,
            template: mut request,
        } = checked;
        request.handler = handler.raw.clone();
        request.phase = Phase::Handle;
        request.context = context;
        // A route that makes cached responses out of date does so when
        // it's called as a tool as well.
        let outdated: Vec<String> = route
            .invalidates
            .iter()
            .filter_map(|target| {
                target.key(&|name| match request.params.get(name)? {
                    Value::String(s) => Some(s.clone()),
                    other => Some(other.to_string()),
                })
            })
            .collect();
        let deadline = ctx.deadline(timeout);
        let reply = ctx.host.call(handler, request, Body::Empty, deadline).await;
        if matches!(&reply, Ok(Reply::Response { response, .. }) if response.status < 400) {
            ctx.invalidate(&outdated).await;
        }
        let response = match reply {
            Ok(Reply::Response { response, .. }) => response,
            Ok(Reply::Continue(_)) => {
                tracing::error!(handler = %handler.raw, "a tool handler sent `continue`, which only before handlers may send");
                return self.error("The tool failed.");
            }
            Err(CallError::Timeout) => {
                return ctx.rejected(Rule::Timeout, self.error(timed_out(timeout)));
            }
            Err(e) => {
                tracing::error!(handler = %handler.raw, tool = %self.tool.name, "{e}");
                return self.error(if ctx.host.dev() {
                    format!("The tool failed: {e}")
                } else {
                    "The tool failed.".to_string()
                });
            }
        };
        let ok = (200..300).contains(&response.status);
        let json = response.json.as_ref().map(unsworn_proto::Json::to_value);
        let mode = ctx.project.server.response_validation;
        if ok
            && mode != ResponseValidation::Off
            && let Some(rule) = &route.validation.response
        {
            let problem = match &json {
                None => Some("it declares `output` but returned no JSON".to_string()),
                Some(j) => rule.check(j, "result").err().map(|errors| {
                    errors
                        .iter()
                        .map(|e| format!("{}: {}", e.location, e.message))
                        .collect::<Vec<_>>()
                        .join("; ")
                }),
            };
            if let Some(p) = problem {
                tracing::warn!(tool = %self.tool.name, "tool result doesn't match its output schema: {p}");
                ctx.host.step(Step::ResponseInvalid);
                if mode == ResponseValidation::Enforce {
                    return self.rejected(
                        ctx,
                        Rule::ResponseValidation,
                        "The tool's result doesn't match its output schema.",
                    );
                }
            }
        }
        let result = rpc::call_result(rpc::Reply {
            status: response.status,
            json: json.as_ref(),
            text: response.text.as_deref(),
            mcp_content: response.mcp_content.as_ref(),
            other_body: response.body_len.is_some() || response.stream,
        });
        let id = self.msg.id.clone().unwrap_or(Value::Null);
        let body = if self.msg.is_strict() {
            rpc::result(&id, result, Some(&self.mcp.server))
        } else {
            rpc::legacy_result(&id, result)
        };
        json_response(StatusCode::OK, &body)
    }

    /// [`ToolCall::error`], for a call `rule` turned away.
    fn rejected<H: Host>(&self, ctx: &Ctx<'_, H>, rule: Rule, text: impl Into<String>) -> Resp<H> {
        ctx.rejected(rule, self.error(text))
    }

    /// A tool result with `isError: true`, answered by Unsworn.
    fn error<B>(&self, text: impl Into<String>) -> crate::pipeline::host::Response<B> {
        let id = self.msg.id.clone().unwrap_or(Value::Null);
        let body = if self.msg.is_strict() {
            // A proxied server's identity isn't ours to report.
            let server = self.mcp.hosted().then_some(&self.mcp.server);
            rpc::result(&id, rpc::tool_error(text), server)
        } else {
            rpc::legacy_result(&id, rpc::tool_error(text))
        };
        json_response(StatusCode::OK, &body)
    }
}

fn rpc_error<B>(id: Option<&Value>, error: &RpcError) -> crate::pipeline::host::Response<B> {
    let status = StatusCode::from_u16(error.status).unwrap_or(StatusCode::BAD_REQUEST);
    json_response(status, &error.to_json(id))
}

async fn forward<H: Host>(
    ctx: &Ctx<'_, H>,
    upstream: Arc<Proxy>,
    mut parts: http::request::Parts,
    body: Bytes,
    context: Map<String, Value>,
    deadline: crate::pipeline::Deadline,
) -> Resp<H> {
    // The MCP server learns who the caller is, as a handler does.
    crate::pipeline::proxy::forward_context(&mut parts.headers, &context, &upstream);
    ctx.host
        .proxy(ProxyRequest {
            proxy: upstream,
            request: http::Request::from_parts(parts, Body::bytes(Some(body))),
            client_ip: ctx.client_ip,
            context,
            deadline,
        })
        .await
}

/// What a `before` handler's rejection says, for the model.
async fn rejection_text<H: Host>(ctx: &Ctx<'_, H>, resp: Resp<H>) -> String {
    let status = resp.status();
    // A body too long to be a message is left out.
    let bytes = ctx
        .collect(resp.into_body(), 16 * 1024)
        .await
        .unwrap_or_default();
    rpc::rejection_text(status, &bytes)
}
