use super::*;
use crate::cbor;

fn lineage() -> ModelId {
    ModelId::from(FIXTURE_LINEAGE)
}

#[test]
fn every_task_has_exactly_one_canonical_row() {
    let reg = Registry::canonical();
    for task in TaskKind::ALL {
        let matches: Vec<_> = reg.rows().iter().filter(|r| r.task == task).collect();
        assert_eq!(matches.len(), 1, "task {task:?} must have exactly one row");
    }
    assert_eq!(reg.rows().len(), TaskKind::ALL.len());
}

#[test]
fn model_id_and_task_pair_is_unique() {
    let reg = Registry::canonical();
    let mut pairs: Vec<(&str, TaskKind)> = reg
        .rows()
        .iter()
        .map(|r| (r.model_id.as_str(), r.task))
        .collect();
    let n = pairs.len();
    pairs.sort_unstable();
    pairs.dedup();
    assert_eq!(pairs.len(), n, "every (model_id, task) must be unique");
}

#[test]
fn the_canonical_inventory_is_one_lineage_at_one_version() {
    // One engine release ships every head, so every row names the same lineage and version.
    let reg = Registry::canonical();
    let (id, ver) = reg.lineage().unwrap();
    assert_eq!(id, &lineage());
    assert_eq!(ver, &ModelVersion::from("1"));
    for row in reg.rows() {
        assert_eq!(&row.model_id, id, "row {:?} left the lineage", row.task);
        assert_eq!(
            &row.canonical_version, ver,
            "row {:?} off-version",
            row.task
        );
    }
    assert!(Registry::invariants_hold(reg.rows()));
}

#[test]
fn the_invariant_rejects_a_second_lineage_or_a_duplicate_head() {
    let reg = Registry::canonical();
    let mut two_lineages = reg.rows().to_vec();
    two_lineages[1].model_id = ModelId::from("other-lineage");
    assert!(!Registry::invariants_hold(&two_lineages));

    let mut skewed = reg.rows().to_vec();
    skewed[2].canonical_version = ModelVersion::from("2");
    assert!(!Registry::invariants_hold(&skewed));

    let mut duplicate = reg.rows().to_vec();
    duplicate.push(duplicate[0].clone());
    assert!(!Registry::invariants_hold(&duplicate));

    let missing = reg.rows()[..2].to_vec();
    assert!(!Registry::invariants_hold(&missing));
}

#[test]
fn lookup_by_model_and_task_resolves_the_owning_head() {
    let reg = Registry::canonical();
    // One lineage spans several tasks: the pair, not the id, picks the row.
    let sem = reg.row_for(&lineage(), TaskKind::SemanticSearch).unwrap();
    assert_eq!(sem.task, TaskKind::SemanticSearch);
    let face = reg.row_for(&lineage(), TaskKind::FaceRecognition).unwrap();
    assert_eq!(face.task, TaskKind::FaceRecognition);
    assert!(
        reg.row_for(&ModelId::from("not-a-real-model"), TaskKind::SemanticSearch)
            .is_none()
    );
    assert!(reg.is_canonical(&lineage()));
    assert!(!reg.is_canonical(&ModelId::from("not-a-real-model")));
    assert_eq!(reg.version_of(&lineage()), Some(&ModelVersion::from("1")));
    assert_eq!(reg.version_of(&ModelId::from("not-a-real-model")), None);
}

#[test]
fn embedding_tasks_declare_dim_and_metric_detection_tasks_do_not() {
    let reg = Registry::canonical();
    assert_eq!(
        reg.dim_for(TaskKind::SemanticSearch),
        Some(EmbeddingDim(512))
    );
    assert_eq!(
        reg.metric_for(TaskKind::SemanticSearch),
        Some(DistanceMetric::Cosine)
    );
    assert_eq!(
        reg.dim_for(TaskKind::FaceRecognition),
        Some(EmbeddingDim(512))
    );
    // The detection head has no stored-embedding spec.
    assert_eq!(reg.dim_for(TaskKind::FaceDetection), None);
}

#[test]
fn check_insert_refuses_unknown_model_admits_known_version() {
    let reg = Registry::canonical();
    // Current canonical pair → accepted with its (dim, metric).
    assert_eq!(
        reg.check_insert(
            TaskKind::SemanticSearch,
            &lineage(),
            &ModelVersion::from("1"),
        ),
        Ok((EmbeddingDim(512), DistanceMetric::Cosine))
    );
    // Unknown model id → NonCanonical (refused at the insert API).
    assert_eq!(
        reg.check_insert(
            TaskKind::SemanticSearch,
            &ModelId::from("not-a-real-model"),
            &ModelVersion::from("1"),
        ),
        Err(RegistryError::NonCanonical {
            task: TaskKind::SemanticSearch,
            model_id: ModelId::from("not-a-real-model"),
        })
    );
    // Known lineage, superseded (old) version → ADMITTED (not refused); it will be stale-flagged.
    assert_eq!(
        reg.check_insert(
            TaskKind::SemanticSearch,
            &lineage(),
            &ModelVersion::from("0"),
        ),
        Ok((EmbeddingDim(512), DistanceMetric::Cosine))
    );
    // A detection head never accepts a stored embedding, even from the canonical lineage.
    assert_eq!(
        reg.check_insert(
            TaskKind::FaceDetection,
            &lineage(),
            &ModelVersion::from("1"),
        ),
        Err(RegistryError::NotAnEmbeddingTask {
            task: TaskKind::FaceDetection
        })
    );
}

#[test]
fn stale_detection_tracks_the_canonical_version() {
    let reg = Registry::canonical();
    let id = lineage();
    // Current pair is not stale; an older version is; another lineage is never current.
    assert!(!reg.is_stale(TaskKind::SemanticSearch, &id, &ModelVersion::from("1")));
    assert!(reg.is_stale(TaskKind::SemanticSearch, &id, &ModelVersion::from("0")));
    assert!(reg.is_current(TaskKind::SemanticSearch, &id, &ModelVersion::from("1")));
    assert!(reg.is_stale(
        TaskKind::SemanticSearch,
        &ModelId::from("retired-lineage"),
        &ModelVersion::from("1")
    ));
}

#[test]
fn task_kind_is_a_closed_enum_with_kebab_wire_strings() {
    // Round-trip the wire string.
    let bytes = cbor::to_canonical_vec(&TaskKind::SemanticSearch).unwrap();
    let as_text: String = cbor::from_slice(&bytes).unwrap();
    assert_eq!(as_text, "semantic-search");
    let back: TaskKind = cbor::from_slice(&bytes).unwrap();
    assert_eq!(back, TaskKind::SemanticSearch);
    // An unknown task value is rejected (not "ignored as future").
    let unknown = cbor::to_canonical_vec(&"telepathy").unwrap();
    assert!(cbor::from_slice::<TaskKind>(&unknown).is_err());
}

#[test]
fn provenance_tuple_round_trips_through_canonical_cbor() {
    let id = lineage();
    let ver = ModelVersion::from("1");
    let id_b = cbor::to_canonical_vec(&id).unwrap();
    let ver_b = cbor::to_canonical_vec(&ver).unwrap();
    assert_eq!(cbor::from_slice::<ModelId>(&id_b).unwrap(), id);
    assert_eq!(cbor::from_slice::<ModelVersion>(&ver_b).unwrap(), ver);
    // Transparent: a ModelId encodes exactly as its string.
    assert_eq!(cbor::from_slice::<String>(&id_b).unwrap(), FIXTURE_LINEAGE);
}

#[test]
fn embedding_format_is_model_and_task_scoped() {
    // Two heads of one lineage are two vector spaces, so the format names both.
    let reg = Registry::canonical();
    let sem = reg.canonical_for(TaskKind::SemanticSearch).unwrap();
    assert_eq!(
        sem.embedding_format(),
        "embedding/ocelia-dev/semantic-search"
    );
    let face = reg.canonical_for(TaskKind::FaceRecognition).unwrap();
    assert_eq!(
        face.embedding_format(),
        "embedding/ocelia-dev/face-recognition"
    );
}

#[test]
fn canonical_rows_are_the_heads_of_the_fixture_lineage() {
    // The compiled-in heads (ai.md § The Engine). `ocelia-dev` is a fixture lineage until a
    // real Ocelia release is pinned by hash (#1276).
    let reg = Registry::canonical();
    assert_eq!(reg.rows().len(), 3);

    let sem = reg.canonical_for(TaskKind::SemanticSearch).unwrap();
    assert_eq!(sem.model_id, lineage());
    assert_eq!(
        sem.output,
        TaskOutput::Embedding {
            dim: EmbeddingDim(512),
            metric: DistanceMetric::Cosine,
        }
    );

    let fdet = reg.canonical_for(TaskKind::FaceDetection).unwrap();
    assert_eq!(fdet.model_id, lineage());
    assert_eq!(fdet.output, TaskOutput::Detection);

    let frec = reg.canonical_for(TaskKind::FaceRecognition).unwrap();
    assert_eq!(frec.model_id, lineage());
    assert_eq!(
        frec.output,
        TaskOutput::Embedding {
            dim: EmbeddingDim(512),
            metric: DistanceMetric::Cosine,
        }
    );

    // Only the two embedding heads declare a stored-vector spec.
    let embedding_heads = reg
        .rows()
        .iter()
        .filter(|r| r.embedding_spec().is_some())
        .count();
    assert_eq!(embedding_heads, 2);
}

#[test]
fn bump_version_advances_every_head_together_and_flags_prior_stale() {
    let mut reg = Registry::canonical();
    let id = lineage();
    // A release bump increments the lineage generation "1" → "2" …
    let next = reg.bump_version().unwrap();
    assert_eq!(next, ModelVersion::from("2"));
    // … for every head at once: one release ships all heads, so none is left behind.
    for task in TaskKind::ALL {
        let row = reg.canonical_for(task).unwrap();
        assert_eq!(
            row.canonical_version, next,
            "head {task:?} must move with the lineage"
        );
        assert!(reg.is_current(task, &id, &next));
        // Everything at the prior generation, on every head, is now stale.
        assert!(reg.is_stale(task, &id, &ModelVersion::from("1")));
    }
    assert_eq!(reg.lineage(), Some((&id, &next)));
    assert!(Registry::invariants_hold(reg.rows()));
    // Bumping again advances monotonically.
    assert_eq!(reg.bump_version().unwrap(), ModelVersion::from("3"));
}

#[test]
fn set_canonical_version_pins_the_whole_lineage() {
    let mut reg = Registry::canonical();
    reg.set_canonical_version(ModelVersion::from("7"));
    for row in reg.rows() {
        assert_eq!(row.canonical_version, ModelVersion::from("7"));
    }
    assert!(Registry::invariants_hold(reg.rows()));
}

#[test]
fn vector_tables_describe_exactly_the_embedding_heads() {
    // The db-side schema description: one partition table per embedding head, keyed by
    // (task, model_id), sized and ranked from the same row the provenance gate reads. The
    // detection head stores no vectors.
    let reg = Registry::canonical();
    let specs = reg.vector_tables();
    assert_eq!(specs.len(), 2);
    let sem = specs
        .iter()
        .find(|s| s.task == TaskKind::SemanticSearch)
        .unwrap();
    assert_eq!(sem.model_id, lineage());
    assert_eq!(sem.dim, EmbeddingDim(512));
    assert_eq!(sem.metric, DistanceMetric::Cosine);
    assert!(specs.iter().any(|s| s.task == TaskKind::FaceRecognition
        && s.model_id == lineage()
        && s.dim == EmbeddingDim(512)));
    assert!(
        !specs.iter().any(|s| s.task == TaskKind::FaceDetection),
        "a detection head must not claim a vector partition"
    );
}

#[test]
fn the_provenance_seam_answers_exactly_as_the_inventory_does() {
    // The vector index sees the registry only through `EmbeddingProvenance`. If that view
    // ever drifted from the inherent methods, `db` would gate on different facts than `ml`.
    let mut reg = Registry::canonical();
    reg.set_canonical_version(ModelVersion::from("7"));
    for task in TaskKind::ALL {
        let row = reg.canonical_for(task);
        assert_eq!(
            EmbeddingProvenance::embedding_spec(&reg, task),
            row.and_then(ModelRow::embedding_spec),
            "embedding_spec drifted for {task:?}"
        );
        assert_eq!(
            EmbeddingProvenance::canonical_model(&reg, task),
            row.map(|r| (r.model_id.clone(), r.canonical_version.clone())),
            "canonical_model drifted for {task:?}"
        );
        assert_eq!(
            EmbeddingProvenance::vector_table(&reg, task),
            reg.vector_tables().into_iter().find(|s| s.task == task),
            "vector_table drifted for {task:?}"
        );
        let id = row.map_or_else(|| ModelId::from("none"), |r| r.model_id.clone());
        let ver = ModelVersion::from("1");
        assert_eq!(
            EmbeddingProvenance::check_insert(&reg, task, &id, &ver),
            reg.check_insert(task, &id, &ver),
            "check_insert drifted for {task:?}"
        );
    }
    // The bumped lineage's partition follows the swap, so the index queries the new version.
    assert_eq!(
        EmbeddingProvenance::canonical_model(&reg, TaskKind::FaceRecognition),
        Some((lineage(), ModelVersion::from("7")))
    );
}

#[test]
fn bump_version_suffixes_a_non_numeric_generation() {
    let mut reg = Registry::canonical();
    reg.set_canonical_version(ModelVersion::from("2024-06"));
    // A non-integer version still changes on a swap (the tuple must differ).
    let next = reg.bump_version().unwrap();
    assert_eq!(next, ModelVersion::from("2024-06+1"));
}
