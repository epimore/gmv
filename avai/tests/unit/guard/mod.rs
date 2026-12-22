use super::*;

#[test]
fn avai_registers_with_explicit_takeover() {
    let mut node = AvaiGuardNode::new(
        "avai-1",
        "inst-1",
        "127.0.0.1",
        "http://127.0.0.1:18080",
        19090,
    );
    let register = node.register_request(NodeResourceSnapshot {
        resources: vec![],
        full: true,
    });
    assert_eq!(register.identity.unwrap().kind, NodeKind::Avai as i32);
    assert!(!register.takeover);
    node.takeover = true;
    assert!(
        node.register_request(NodeResourceSnapshot::default())
            .takeover
    );
}
