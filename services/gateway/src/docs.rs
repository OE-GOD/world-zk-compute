//! Swagger UI endpoint — serves interactive API explorer.
//!
//! `GET /docs` returns an HTML page with Swagger UI pointing at the OpenAPI spec.
//! `GET /docs/openapi.yaml` returns the raw OpenAPI specification.
//!
//! Both endpoints are public (no auth required).

/// Serve the Swagger UI HTML page.
///
/// Swagger UI is loaded from unpkg pinned to an exact swagger-ui-dist version, with
/// SRI hashes of those exact files (sha384 of the files in the npm tarball, whose
/// sha512 matches the registry's `dist.integrity`). To upgrade, change the version
/// in both URLs and recompute both `integrity` values.
pub async fn swagger_ui() -> axum::response::Html<String> {
    axum::response::Html(
        r#"<!DOCTYPE html>
<html><head><title>World ZK Compute API</title>
<link rel="stylesheet" href="https://unpkg.com/swagger-ui-dist@5.34.1/swagger-ui.css" integrity="sha384-4c3vsE5f+trhFyHrFrLM1fFGUn531NIaC7dcqEWIJdoRQJ5CkJbSuSCwXLpaS1KF" crossorigin="anonymous">
</head><body>
<div id="swagger-ui"></div>
<script src="https://unpkg.com/swagger-ui-dist@5.34.1/swagger-ui-bundle.js" integrity="sha384-XFYN47VzPiDY6qPtxYKg0nqUeW/upo20xf1j2SUE7gT/i35FJB4cuS/71Iegzk8Z" crossorigin="anonymous"></script>
<script>SwaggerUIBundle({url: '/docs/openapi.yaml', dom_id: '#swagger-ui'})</script>
</body></html>"#
            .into(),
    )
}

/// Serve the raw OpenAPI specification.
pub async fn openapi_spec() -> String {
    include_str!("../../verifier/openapi.yaml").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_swagger_ui_contains_swagger_elements() {
        let html = swagger_ui().await;
        let body = html.0;
        assert!(body.contains("swagger-ui"));
        assert!(body.contains("/docs/openapi.yaml"));
        assert!(body.contains("SwaggerUIBundle"));
    }

    #[tokio::test]
    async fn test_swagger_ui_assets_are_pinned_with_integrity() {
        let body = swagger_ui().await.0;
        let mut assets = 0;
        for tag in body.split('<').filter(|t| t.contains("unpkg.com")) {
            assets += 1;
            assert!(
                tag.contains("swagger-ui-dist@5.34.1/"),
                "asset not pinned to an exact version: <{tag}"
            );
            assert!(
                tag.contains("integrity=\"sha384-"),
                "asset has no SRI hash: <{tag}"
            );
            assert!(
                tag.contains("crossorigin=\"anonymous\""),
                "asset has no crossorigin: <{tag}"
            );
        }
        assert_eq!(assets, 2, "expected the CSS and the JS bundle");
    }

    #[tokio::test]
    async fn test_openapi_spec_returns_yaml() {
        let spec = openapi_spec().await;
        assert!(spec.contains("openapi:"));
        assert!(spec.contains("World ZK Compute"));
    }
}
