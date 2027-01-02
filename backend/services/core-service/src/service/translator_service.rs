//! The translator passthrough (same-language stub until an external
//! provider lands).

use std::sync::Arc;

use tonic::{Request, Response, Status};

use crate::state::AppState;

use proto::proto::translator::service::v1 as translatorv1;

// ── Translator ───────────────────────────────────────────────────────

pub struct TranslatorService {
    pub state: Arc<AppState>,
}

#[async_trait::async_trait]
impl translatorv1::translator_service_server::TranslatorService for TranslatorService {
    async fn translate(
        &self,
        request: Request<translatorv1::TranslateRequest>,
    ) -> Result<Response<translatorv1::TranslateResponse>, Status> {
        // The provider bridge (google/baidu/alibaba/volc, the reference's
        // pkg/translator) lands with the outbound-API phase; the identity
        // passthrough keeps the contract live for same-language calls.
        let _ = &self.state;
        let req = request.into_inner();
        let content = req.content.unwrap_or_default();
        Ok(Response::new(translatorv1::TranslateResponse {
            translated_content: Some(content.clone()),
            raw_content: Some(content),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::state_bare;
    use proto::proto::translator::service::v1::translator_service_server::TranslatorService as _;

    #[tokio::test]
    async fn translate_echoes_the_content_back_verbatim() {
        // No provider yet: the same-language passthrough over a state that
        // never touches the database.
        let svc = TranslatorService {
            state: state_bare(),
        };
        let got = svc
            .translate(Request::new(translatorv1::TranslateRequest {
                source_language: Some("en".into()),
                target_language: Some("zh".into()),
                content: Some("hello world".into()),
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.translated_content.as_deref(), Some("hello world"));
        assert_eq!(got.raw_content.as_deref(), Some("hello world"));

        // A missing content echoes the empty string.
        let svc = TranslatorService {
            state: state_bare(),
        };
        let got = svc
            .translate(Request::new(translatorv1::TranslateRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.translated_content.as_deref(), Some(""));
        assert_eq!(got.raw_content.as_deref(), Some(""));
    }
}
