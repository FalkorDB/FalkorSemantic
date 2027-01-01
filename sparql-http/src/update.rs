//! The update operation of the SPARQL 1.1 Protocol, which runs through `RDF.UPDATE`.

use std::{net::IpAddr, sync::Arc};

use axum::{
    extract::Request,
    http::{Method, StatusCode},
    response::{IntoResponse, Response},
};
use redis::RedisError;
use tokio::time::Instant;

use crate::{
    access::Grant, graph_store::write_error, is_backend_timeout, read, reply_text, Endpoint,
    HttpError, Operation,
};

pub(crate) const UPDATE: Operation = Operation {
    text: "update",
    default_graph: "using-graph-uri",
    named_graph: "using-named-graph-uri",
    options: ["USING", "USING_NAMED"],
    media_type: "application/sparql-update",
    methods: "POST",
    refused: &["query", "default-graph-uri", "named-graph-uri"],
    refusal: "Queries are not supported here. Send them to /datasets/<dataset>/sparql",
};

/// What `RDF.UPDATE` says after the number of the step that failed. Servers since 0.3.0 also send the
/// code `PARTIAL`, and `: ` before the reason.
const PARTIAL: &str = " failed, and changes before the failure stay";

/// How the error of `RDF.UPDATE` for a document that the server may not get ends
const NOT_ALLOWED: &str = "> is not allowed. RDF_REMOTE_DOCUMENTS must have this exact IRI";

/// The answer for an update that failed. The client must know whether something can have changed.
fn update_error(key: &str, error: &RedisError) -> HttpError {
    let reply = reply_text(error).unwrap_or_default();
    if reply.starts_with("SPARQL parse error: ") || reply.starts_with("Translation error: ") {
        return HttpError::bad_request(format!("Unsupported SPARQL update: {reply}"));
    }
    // All documents are loaded before the first change.
    if reply.starts_with("LOAD error: ") {
        let is_refused = reply.ends_with(NOT_ALLOWED);
        let status = if is_refused {
            StatusCode::BAD_REQUEST
        } else {
            StatusCode::BAD_GATEWAY
        };
        return HttpError::new(status, reply);
    }
    let partial = if let Some(reply) = reply.strip_prefix("PARTIAL ") {
        Some(reply.split_once(": ").unwrap_or((reply, "")))
    } else {
        reply
            .split_once(": ")
            .filter(|(message, _)| message.starts_with("Step ") && message.ends_with(PARTIAL))
    };
    if let Some((message, reason)) = partial {
        eprintln!("RDF.UPDATE on graph {key} failed: {error}");
        return if is_backend_timeout(error, Some(reason)) {
            HttpError::new(StatusCode::GATEWAY_TIMEOUT, message)
        } else if reason.starts_with("Graph <") && reason.ends_with("> already exists") {
            HttpError::new(StatusCode::CONFLICT, format!("{message}: {reason}"))
        } else {
            HttpError::new(StatusCode::BAD_GATEWAY, message)
        };
    }
    write_error(HttpError::execution(key, "RDF.UPDATE", error))
}

impl Endpoint {
    pub(crate) async fn handle_update(
        self: &Arc<Self>,
        peer: IpAddr,
        dataset: &str,
        request: Request,
    ) -> Result<Response, HttpError> {
        let user = self.authenticated(peer, request.headers())?;
        if request.method() != Method::POST {
            return Err(HttpError::method_not_allowed(UPDATE.methods));
        }
        self.check_origin(peer, request.headers())?;
        // What an update reads can decide whether it fails, or what a later one does. So a caller
        // who can only write would learn what is stored.
        self.granted(user, dataset, Grant::Read)?;
        let key = self.writable(user, dataset)?;
        let deadline = Instant::now() + self.query_timeout;
        let upload = self.upload_permit()?;
        let received =
            tokio::time::timeout_at(deadline, read(request, self.max_request_bytes, &UPDATE))
                .await
                .map_err(|_| HttpError::body_timed_out())??;
        drop(upload);
        let permit = self.query_permit()?;
        let base = self.dataset_url(dataset, "update");
        let update = format!("BASE <{base}>\n{}", received.text);
        let mut options = vec!["CREATE"];
        options.extend(received.dataset.iter().map(String::as_str));
        let (result, _permit) = self
            .command::<redis::Value>("RDF.UPDATE", key, &update, &options, permit, deadline)
            .await
            .map_err(write_error)?;
        result.map_err(|error| update_error(key, &error))?;
        Ok(StatusCode::NO_CONTENT.into_response())
    }
}
