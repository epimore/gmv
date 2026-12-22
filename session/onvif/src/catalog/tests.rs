use gmv_protocol::session::onvif::v1::{Channel, MediaVersion, Profile};

use super::*;

fn inventory(bindings: &[(&str, &[&str])]) -> Inventory {
    Inventory {
        info: DeviceInfo {
            manufacturer: "Fixture".into(),
            model: "NVR".into(),
            serial_number: "01".into(),
            ..DeviceInfo::default()
        },
        media_version: MediaVersion::Media2,
        channels: bindings
            .iter()
            .map(|(source, tokens)| Channel {
                channel_id: (*source).into(),
                profiles: tokens
                    .iter()
                    .map(|token| Profile {
                        profile_id: (*token).into(),
                        ..Profile::default()
                    })
                    .collect(),
            })
            .collect(),
    }
}

#[tokio::test]
async fn real_sqlite_preserves_identity_and_last_verified_mapping_across_restart() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("catalog.db");
    let addresses = ["http://192.0.2.1/device", "http://192.0.2.2/device"];
    let full: &[(&str, &[&str])] = &[
        ("source-a", &["main-a", "sub-a"]),
        ("source-b", &["main-b"]),
    ];
    let catalog = Catalog::open(&path).await.unwrap();
    let original = catalog
        .enroll(addresses[0], "fixture", inventory(full))
        .await
        .unwrap();
    let duplicate = catalog
        .enroll(addresses[0], "fixture", inventory(full))
        .await
        .unwrap();
    assert_eq!(original, duplicate);

    let record = catalog.get(&original.device_id).await.unwrap();
    let verified = catalog
        .refresh(&record, addresses[0], inventory(full))
        .await
        .unwrap();
    assert_eq!(verified.revision, original.revision);
    assert_eq!(
        catalog
            .refresh(&record, addresses[0], inventory(full))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::Aborted
    );

    let current = catalog.get(&original.device_id).await.unwrap();
    let drift = inventory(&[
        ("source-a", &["main-a"]),
        ("source-b", &["main-b", "sub-a"]),
    ]);
    assert_eq!(
        catalog
            .refresh(&current, addresses[0], drift)
            .await
            .unwrap_err()
            .code(),
        tonic::Code::FailedPrecondition
    );
    catalog.mark_stale(&current).await.unwrap();
    catalog.close().await;

    let catalog = Catalog::open(&path).await.unwrap();
    let stale = catalog.get(&original.device_id).await.unwrap();
    assert!(stale.snapshot.stale);
    assert_eq!(stale.snapshot.channels, original.channels);
    let relocated = catalog
        .refresh(
            &stale,
            addresses[1],
            inventory(&[("source-a", &["main-a"]), ("source-b", &["main-b"])]),
        )
        .await
        .unwrap();
    assert!(!relocated.stale);
    assert_eq!(relocated.device_id, original.device_id);
    assert_eq!(relocated.revision, original.revision + 1);
    assert_eq!(relocated.channels[0].profiles.len(), 1);
    let listed = catalog.list().await.unwrap();
    assert_eq!(
        listed,
        vec![Device {
            channels: Vec::new(),
            ..relocated
        }]
    );
    catalog.close().await;
}

#[tokio::test]
async fn deleted_profile_binding_survives_restart_and_requires_exact_confirmation() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("binding.sqlite");
    let address = "http://192.0.2.1/device";
    let catalog = Catalog::open(&path).await.unwrap();
    let value = catalog
        .enroll(
            address,
            "fixture",
            inventory(&[
                ("source-a", &["main", "removed"]),
                ("source-b", &["second"]),
            ]),
        )
        .await
        .unwrap();
    let before = catalog.get(&value.device_id).await.unwrap();
    let removed = catalog
        .refresh(
            &before,
            address,
            inventory(&[("source-a", &["main"]), ("source-b", &["second"])]),
        )
        .await
        .unwrap();
    catalog.close().await;

    let catalog = Catalog::open(&path).await.unwrap();
    let record = catalog.get(&value.device_id).await.unwrap();
    let moved = &[
        ("source-a", &["main"][..]),
        ("source-b", &["second", "removed"][..]),
    ];
    assert_eq!(
        catalog
            .refresh(&record, address, inventory(moved))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::FailedPrecondition
    );
    assert_eq!(
        catalog.get(&value.device_id).await.unwrap().snapshot,
        removed
    );
    let confirmation = ProfileRebind {
        profile_id: "removed".to_string(),
        previous_channel_id: "source-a".to_string(),
        new_channel_id: "source-b".to_string(),
    };
    let updated = catalog
        .refresh_confirmed(&record, address, inventory(moved), &[confirmation])
        .await
        .unwrap();
    assert_eq!(updated.revision, removed.revision + 1);
    assert_eq!(updated.channels[1].profiles[1].profile_id, "removed");
    assert_eq!(
        catalog
            .refresh(&record, address, inventory(moved))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::Aborted
    );
}

#[tokio::test]
async fn profile_rebind_requires_the_complete_set_after_restart() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("catalog.sqlite");
    let address = "http://192.0.2.10/onvif/device_service";
    let catalog = Catalog::open(&path).await.unwrap();
    let original = catalog
        .enroll(
            address,
            "fixture",
            inventory(&[("source-a", &["a", "b"]), ("source-b", &["c"])]),
        )
        .await
        .unwrap();
    let record = catalog.get(&original.device_id).await.unwrap();
    let removed = catalog
        .refresh(
            &record,
            address,
            inventory(&[("source-a", &["b"]), ("source-b", &["c"])]),
        )
        .await
        .unwrap();
    drop(catalog);

    let catalog = Catalog::open(&path).await.unwrap();
    let record = catalog.get(&original.device_id).await.unwrap();
    let moved = &[("source-b", &["c", "b", "a"][..])];
    let changes = ["a", "b"].map(|profile_id| ProfileRebind {
        profile_id: profile_id.to_owned(),
        previous_channel_id: "source-a".to_owned(),
        new_channel_id: "source-b".to_owned(),
    });
    let mut wrong = changes.clone();
    wrong[1].previous_channel_id = "different-source".to_owned();
    let duplicate = [changes[0].clone(), changes[0].clone()];
    let mut extra = changes.to_vec();
    extra.push(ProfileRebind {
        profile_id: "c".to_owned(),
        previous_channel_id: "source-a".to_owned(),
        new_channel_id: "source-b".to_owned(),
    });
    for confirmation in [&[][..], &changes[..1], &wrong, &duplicate, &extra] {
        let rejected = catalog
            .refresh_confirmed(&record, address, inventory(moved), confirmation)
            .await
            .unwrap_err();
        assert_eq!(rejected.code(), tonic::Code::FailedPrecondition);
        assert_eq!(
            ProfileRebindSet::decode(rejected.details())
                .unwrap()
                .changes,
            changes
        );
        assert_eq!(
            catalog.get(&original.device_id).await.unwrap().snapshot,
            removed
        );
    }
    let [first, second] = changes;
    let updated = catalog
        .refresh_confirmed(&record, address, inventory(moved), &[second, first])
        .await
        .unwrap();
    assert_eq!(updated.revision, removed.revision + 1);
    drop(catalog);

    let catalog = Catalog::open(&path).await.unwrap();
    let record = catalog.get(&original.device_id).await.unwrap();
    assert_eq!(record.snapshot, updated);
    let verified = catalog
        .refresh(&record, address, inventory(moved))
        .await
        .unwrap();
    assert_eq!(verified.revision, updated.revision);
}
