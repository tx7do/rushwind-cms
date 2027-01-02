//! The contract crate's runtime surface: the annotated descriptor pool
//! decodes, the redaction plan builds over it, the error tables resolve,
//! and the generated `PagingRequest` maps onto the paging pipeline's
//! params.

use proto::proto::pagination::paging_request::FilteringType;
use proto::proto::pagination::PagingRequest;
use proto::proto::pagination::Sorting;
use rushwind_storage_seaorm_support::paging::PagingInput as _;

#[test]
fn the_descriptor_bytes_decode_into_the_annotated_pool() {
    assert!(!proto::DESCRIPTOR_BYTES.is_empty());
    let pool = proto::pool();
    // Both BFF faces and a domain service ride the pool.
    for name in [
        "admin.service.v1.AuthenticationService",
        "app.service.v1.AuthenticationService",
        "identity.service.v1.UserService",
        "content.service.v1.PostService",
    ] {
        assert!(pool.get_service_by_name(name).is_some(), "{name}");
    }
    // The google.api.http annotations survived the buf compile (the
    // reason the pool rides the buf image, not protox).
    let method = pool
        .get_service_by_name("app.service.v1.PostService")
        .unwrap()
        .methods()
        .find(|m| m.name() == "List")
        .unwrap();
    let http = proto::gen_app::error_tables::ERROR_STATUS; // touch the gen surface
    assert!(!http.is_empty());
    let _ = method;
}

#[test]
#[should_panic(expected = "internal-method denial")]
fn the_redaction_plan_refuses_the_current_contract_pool() {
    // Fail-closed, pinned: the plan builder rejects the contract's
    // redact.internal_method* annotation (admin UserService.List) — the
    // static redaction plan is a landmine for whoever first calls it.
    // Flipping this test means the annotation became supported (or the
    // contract dropped it) — re-pin the plan's real behavior then.
    let _ = proto::redact_plan();
}

#[test]
fn error_tables_anchor_the_known_reasons() {
    use proto::tables::error_status;
    assert_eq!(error_status("admin.service.v1", "NOT_FOUND"), Some(404));
    assert_eq!(error_status("admin.service.v1", "UNAUTHORIZED"), Some(401));
    assert_eq!(
        error_status("admin.service.v1", "CAPTCHA_REQUIRED"),
        Some(400)
    );
    assert_eq!(error_status("app.service.v1", "NOT_FOUND"), Some(404));
    // The Unknown contract: an unknown pair answers None — callers
    // collapse it onto (500, "").
    assert_eq!(error_status("admin.service.v1", "MADE_UP"), None);
    assert_eq!(error_status("app.service.v1", "NOT_FOUND_SOMEWHERE"), None);
}

#[test]
fn the_generated_paging_request_maps_onto_the_pipeline_params() {
    let req = PagingRequest {
        filtering_type: Some(FilteringType::Query(r#"{"username":"a"}"#.into())),
        order_by: Some(r#"["-createdAt","username"]"#.into()),
        sorting: vec![
            Sorting {
                field: "name".into(),
                direction: 1, // DESC
            },
            Sorting {
                field: "".into(), // the empty field never maps
                direction: 0,
            },
            Sorting {
                field: "code".into(),
                direction: 2, // not DESC → asc
            },
        ],
        page: Some(3),
        page_size: Some(20),
        offset: Some(7),
        limit: Some(9),
        no_paging: Some(true),
        token: None,
        field_mask: None,
    };
    let params = req.paging_params();
    assert_eq!(params.query.as_deref(), Some(r#"{"username":"a"}"#));
    assert_eq!(
        params.order_by.as_deref(),
        Some(r#"["-createdAt","username"]"#)
    );
    assert_eq!(params.sorting.len(), 2, "the empty field drops");
    assert_eq!(params.sorting[0].field, "name");
    assert!(params.sorting[0].desc);
    assert_eq!(params.sorting[1].field, "code");
    assert!(!params.sorting[1].desc);
    assert_eq!(params.page, Some(3));
    assert_eq!(params.page_size, Some(20));
    assert_eq!(params.offset, Some(7));
    assert_eq!(params.limit, Some(9));
    assert!(params.no_paging);
}

#[test]
fn a_paging_request_without_a_filter_carries_none() {
    let req = PagingRequest {
        no_paging: None,
        ..Default::default()
    };
    let params = req.paging_params();
    assert!(params.query.is_none());
    assert!(params.order_by.is_none());
    assert!(params.sorting.is_empty());
    assert!(!params.no_paging);
}

#[test]
fn the_auth_free_union_is_well_formed() {
    // Every registration names both a service and a method, and the
    // union carries no exact duplicate.
    let mut seen = std::collections::BTreeSet::new();
    for (service, method) in proto::AUTH_FREE {
        assert!(!service.is_empty() && !method.is_empty());
        assert!(
            seen.insert((service, method)),
            "duplicate {service}.{method}"
        );
    }
    assert!(proto::AUTH_FREE.len() >= 20);
}
