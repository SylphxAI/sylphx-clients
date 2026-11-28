use serde::Deserialize;
use serde_json::{from_value, json};
use sylphx::common::ResourceMeta;
use sylphx::workflows::{ListRunsResponse, Run, RunState};

#[test]
fn legacy_run_nulls_decode_like_omitted_fields() {
    let name = "orgs/o/projects/p/envs/e/workflows/w/runs/r";
    let run: Run = from_value(json!({
        "name": name,
        "state": "running",
        "uid": null,
        "workflowGeneration": null,
        "input": {"argument": null, "items": [null]},
        "scheduleTime": null,
        "startTime": null,
        "endTime": null,
        "output": null,
        "error": null,
        "attemptCount": 0
    }))
    .unwrap();
    assert_eq!(
        run,
        from_value::<Run>(json!({
            "name": name, "state": "running", "input": {"argument": null, "items": [null]}
        }))
        .unwrap()
    );
    assert_eq!(run.state, Some(RunState::Running));
    assert_eq!(run.input, Some(json!({"argument": null, "items": [null]})));
    for malformed in [
        json!({"scheduleTime": 42}),
        json!({"workflowGeneration": "x"}),
    ] {
        assert!(from_value::<Run>(malformed).is_err());
    }
}

#[test]
fn null_collections_are_empty_but_non_null_data_is_preserved() {
    assert_eq!(
        from_value::<ListRunsResponse>(json!({"runs": null})).unwrap(),
        ListRunsResponse::default()
    );
    assert_eq!(
        from_value::<ResourceMeta>(json!({"labels": null})).unwrap(),
        ResourceMeta::default()
    );

    #[derive(Debug, PartialEq, Deserialize)]
    struct Integers {
        #[serde(default, with = "sylphx::runtime::vec_int64")]
        values: Vec<u64>,
    }
    for wire in [json!({}), json!({"values": null}), json!({"values": []})] {
        assert!(from_value::<Integers>(wire).unwrap().values.is_empty());
    }
    assert_eq!(
        from_value::<Integers>(json!({"values": ["18446744073709551615", 2]}))
            .unwrap()
            .values,
        [u64::MAX, 2]
    );
    assert!(from_value::<Integers>(json!({"values": [null]})).is_err());
}
