use aide::{
    openapi::{
        Header, OpenApi, Parameter, ParameterData, ParameterSchemaOrContent, ReferenceOr,
        SchemaObject, StatusCode,
    },
    transform::{TransformOperation, TransformResponse},
};
use axum::Json;
use schemars::json_schema;

use super::Problem;

pub(super) const TICKET_SECURITY: &str = "fileTicket";

pub(super) fn document_extractor_errors(api: &mut OpenApi) {
    let Some(paths) = &mut api.paths else { return };
    for (path, item) in &mut paths.paths {
        if !path.starts_with("/v1/") {
            continue;
        }
        let ReferenceOr::Item(item) = item else {
            continue;
        };
        for operation in [
            &mut item.get,
            &mut item.put,
            &mut item.post,
            &mut item.delete,
            &mut item.options,
            &mut item.head,
            &mut item.patch,
            &mut item.trace,
        ]
        .into_iter()
        .flatten()
        {
            let has_json = matches!(&operation.request_body, Some(ReferenceOr::Item(body))
                if body.content.contains_key("application/json"));
            let has_parameters = operation.parameters.iter().any(|parameter| {
                matches!(
                    parameter,
                    ReferenceOr::Item(Parameter::Path { .. } | Parameter::Query { .. })
                )
            });
            if !has_json && !has_parameters {
                continue;
            }

            // Match access_log's extractor rejection mapping. Keep route-specific JSON errors.
            let responses = &mut operation
                .responses
                .get_or_insert_with(Default::default)
                .responses;
            responses.retain(|status, response| {
                !matches!(status, StatusCode::Code(400 | 415 | 422))
                    || !matches!(response, ReferenceOr::Item(response)
                        if response.content.len() == 1 && response.content.contains_key("text/plain"))
            });
            let needs_bad_request = !responses.contains_key(&StatusCode::Code(400));
            let needs_body_limit = has_json && !responses.contains_key(&StatusCode::Code(413));
            if needs_bad_request {
                let _ = TransformOperation::new(operation).response_with::<400, Json<Problem>, _>(
                    |r| r.description("Invalid request parameters or body"),
                );
            }
            if needs_body_limit {
                let _ = TransformOperation::new(operation).response_with::<413, String, _>(|r| {
                    text_media_type(r, "text/plain").description("Request body too large")
                });
            }
        }
    }
}

pub(super) fn media_types<'a, T>(
    mut response: TransformResponse<'a, T>,
    types: &[&str],
) -> TransformResponse<'a, T> {
    let content = &mut response.inner().content;
    if let Some((_, media)) = content.pop() {
        content.extend(types.iter().map(|&name| (name.into(), media.clone())));
    }
    response
}

pub(super) fn text_media_type<'a, T>(
    response: TransformResponse<'a, T>,
    content_type: &str,
) -> TransformResponse<'a, T> {
    let mut response = media_types(response, &[content_type]);
    if let Some(media) = response.inner().content.get_mut(content_type) {
        media.schema = Some(string_schema());
    }
    response
}

fn string_schema() -> SchemaObject {
    SchemaObject {
        json_schema: json_schema!({ "type": "string" }),
        example: None,
        external_docs: None,
    }
}

pub(super) fn request_header<'a>(
    mut op: TransformOperation<'a>,
    name: &str,
    description: &str,
) -> TransformOperation<'a> {
    op.inner_mut()
        .parameters
        .push(ReferenceOr::Item(Parameter::Header {
            parameter_data: ParameterData {
                name: name.into(),
                description: Some(description.into()),
                required: false,
                deprecated: None,
                format: ParameterSchemaOrContent::Schema(string_schema()),
                example: None,
                examples: Default::default(),
                explode: None,
                extensions: Default::default(),
            },
            style: Default::default(),
        }));
    op
}

pub(super) fn response_header<'a, T>(
    mut response: TransformResponse<'a, T>,
    name: &str,
    description: &str,
) -> TransformResponse<'a, T> {
    response.inner().headers.insert(
        name.into(),
        ReferenceOr::Item(Header {
            description: Some(description.into()),
            style: Default::default(),
            required: true,
            deprecated: None,
            format: ParameterSchemaOrContent::Schema(string_schema()),
            example: None,
            examples: Default::default(),
            extensions: Default::default(),
        }),
    );
    response
}
