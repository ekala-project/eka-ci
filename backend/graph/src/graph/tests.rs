use super::test_util::make_test_drv;
use super::*;

#[test]
fn test_insert_and_get_node() {
    let mut graph = BuildGraph::new(1000);
    let drv = make_test_drv("abc123", DrvBuildState::Queued);
    let drv_id = drv.drv_path.clone();

    graph.insert_node(drv);

    assert!(graph.get_node(&drv_id).is_some());
    assert_eq!(graph.node_count(), 1);
}

#[test]
fn test_add_edge() {
    let mut graph = BuildGraph::new(1000);

    let drv_a = make_test_drv("aaa", DrvBuildState::Queued);
    let drv_b = make_test_drv("bbb", DrvBuildState::Completed(DrvBuildResult::Success));

    let id_a = drv_a.drv_path.clone();
    let id_b = drv_b.drv_path.clone();

    graph.insert_node(drv_a);
    graph.insert_node(drv_b);

    // A depends on B
    graph.add_edge(id_a.clone(), id_b.clone());

    let deps = graph.get_dependencies(&id_a);
    assert_eq!(deps.len(), 1);
    assert!(deps.contains(&id_b));

    let dependents = graph.get_dependents(&id_b);
    assert_eq!(dependents.len(), 1);
    assert!(dependents.contains(&id_a));
}

#[test]
fn test_is_buildable() {
    let mut graph = BuildGraph::new(1000);

    let drv_a = make_test_drv("aaa", DrvBuildState::Queued);
    let drv_b = make_test_drv("bbb", DrvBuildState::Completed(DrvBuildResult::Success));
    let drv_c = make_test_drv("ccc", DrvBuildState::Queued);

    let id_a = drv_a.drv_path.clone();
    let id_b = drv_b.drv_path.clone();
    let id_c = drv_c.drv_path.clone();

    graph.insert_node(drv_a);
    graph.insert_node(drv_b);
    graph.insert_node(drv_c);

    // A depends on B (success) and C (queued)
    graph.add_edge(id_a.clone(), id_b.clone());
    graph.add_edge(id_a.clone(), id_c.clone());

    // A is not buildable because C is not complete
    assert!(!graph.is_buildable(&id_a));

    // Update C to success
    graph.update_state(&id_c, DrvBuildState::Completed(DrvBuildResult::Success));

    // Now A is buildable
    assert!(graph.is_buildable(&id_a));
}

#[test]
fn test_propagate_failure() {
    let mut graph = BuildGraph::new(1000);

    // Create a chain: A -> B -> C (A depends on B, B depends on C)
    let drv_a = make_test_drv("aaa", DrvBuildState::Queued);
    let drv_b = make_test_drv("bbb", DrvBuildState::Queued);
    let drv_c = make_test_drv("ccc", DrvBuildState::Queued);

    let id_a = drv_a.drv_path.clone();
    let id_b = drv_b.drv_path.clone();
    let id_c = drv_c.drv_path.clone();

    graph.insert_node(drv_a);
    graph.insert_node(drv_b);
    graph.insert_node(drv_c);

    graph.add_edge(id_a.clone(), id_b.clone());
    graph.add_edge(id_b.clone(), id_c.clone());

    // C fails
    graph.update_state(&id_c, DrvBuildState::Completed(DrvBuildResult::Failure));
    let blocked = graph.propagate_failure(&id_c);

    // Both A and B should be blocked
    assert_eq!(blocked.len(), 2);
    assert!(blocked.contains(&id_a));
    assert!(blocked.contains(&id_b));

    // Check states
    assert_eq!(
        graph.get_node(&id_a).unwrap().build_state,
        DrvBuildState::TransitiveFailure
    );
    assert_eq!(
        graph.get_node(&id_b).unwrap().build_state,
        DrvBuildState::TransitiveFailure
    );
}

#[test]
fn test_reverse_reachable_from_set_single_seed() {
    let mut graph = BuildGraph::new(1000);

    // A -> B -> C  (A depends on B, B depends on C)
    let drv_a = make_test_drv("aaa", DrvBuildState::Queued);
    let drv_b = make_test_drv("bbb", DrvBuildState::Queued);
    let drv_c = make_test_drv("ccc", DrvBuildState::Queued);
    let id_a = drv_a.drv_path.clone();
    let id_b = drv_b.drv_path.clone();
    let id_c = drv_c.drv_path.clone();
    graph.insert_node(drv_a);
    graph.insert_node(drv_b);
    graph.insert_node(drv_c);
    graph.add_edge(id_a.clone(), id_b.clone());
    graph.add_edge(id_b.clone(), id_c.clone());

    // From C we should reach C, B, A
    let reachable = graph.reverse_reachable_from_set(std::slice::from_ref(&id_c));
    assert_eq!(reachable.len(), 3);
    assert!(reachable.contains(&id_a));
    assert!(reachable.contains(&id_b));
    assert!(reachable.contains(&id_c));
}

#[test]
fn test_reverse_reachable_from_set_shared_descendants() {
    // Diamond:
    //       A
    //      / \
    //     B   C
    //      \ /
    //       D     (A depends on B and C; B and C depend on D)
    let mut graph = BuildGraph::new(1000);
    let drv_a = make_test_drv("aaa", DrvBuildState::Queued);
    let drv_b = make_test_drv("bbb", DrvBuildState::Queued);
    let drv_c = make_test_drv("ccc", DrvBuildState::Queued);
    let drv_d = make_test_drv("ddd", DrvBuildState::Queued);
    let id_a = drv_a.drv_path.clone();
    let id_b = drv_b.drv_path.clone();
    let id_c = drv_c.drv_path.clone();
    let id_d = drv_d.drv_path.clone();
    graph.insert_node(drv_a);
    graph.insert_node(drv_b);
    graph.insert_node(drv_c);
    graph.insert_node(drv_d);
    graph.add_edge(id_a.clone(), id_b.clone());
    graph.add_edge(id_a.clone(), id_c.clone());
    graph.add_edge(id_b.clone(), id_d.clone());
    graph.add_edge(id_c.clone(), id_d.clone());

    // Seeds = {B, C}. Union covers B, C, A (shared dependent).
    let reachable = graph.reverse_reachable_from_set(&[id_b.clone(), id_c.clone()]);
    assert_eq!(reachable.len(), 3);
    assert!(reachable.contains(&id_a));
    assert!(reachable.contains(&id_b));
    assert!(reachable.contains(&id_c));
    assert!(!reachable.contains(&id_d));
}

#[test]
fn test_reverse_reachable_from_set_missing_seed() {
    use std::str::FromStr;

    let mut graph = BuildGraph::new(1000);
    let drv_a = make_test_drv("aaa", DrvBuildState::Queued);
    let id_a = drv_a.drv_path.clone();
    graph.insert_node(drv_a);

    let phantom =
        DrvId::from_str("/nix/store/00000000000000000000000000000099-phantom.drv").unwrap();

    // Mix of valid + invalid seed: only the valid one should contribute.
    let reachable = graph.reverse_reachable_from_set(&[id_a.clone(), phantom.clone()]);
    assert_eq!(reachable.len(), 1);
    assert!(reachable.contains(&id_a));
    assert!(!reachable.contains(&phantom));
}

#[test]
fn test_reverse_reachable_from_set_empty_seeds() {
    let graph = BuildGraph::new(1000);
    let reachable = graph.reverse_reachable_from_set(&[]);
    assert!(reachable.is_empty());
}

#[test]
fn test_blast_radius_per_seed() {
    // A -> B -> C  ;  D (isolated leaf)
    let mut graph = BuildGraph::new(1000);
    let drv_a = make_test_drv("aaa", DrvBuildState::Queued);
    let drv_b = make_test_drv("bbb", DrvBuildState::Queued);
    let drv_c = make_test_drv("ccc", DrvBuildState::Queued);
    let drv_d = make_test_drv("ddd", DrvBuildState::Queued);
    let id_a = drv_a.drv_path.clone();
    let id_b = drv_b.drv_path.clone();
    let id_c = drv_c.drv_path.clone();
    let id_d = drv_d.drv_path.clone();
    graph.insert_node(drv_a);
    graph.insert_node(drv_b);
    graph.insert_node(drv_c);
    graph.insert_node(drv_d);
    graph.add_edge(id_a.clone(), id_b.clone());
    graph.add_edge(id_b.clone(), id_c.clone());

    let radii =
        graph.blast_radius_per_seed(&[id_a.clone(), id_b.clone(), id_c.clone(), id_d.clone()]);

    // A has nothing depending on it => 0.
    assert_eq!(radii.get(&id_a).copied(), Some(0));
    // B has A => 1.
    assert_eq!(radii.get(&id_b).copied(), Some(1));
    // C has B and A => 2.
    assert_eq!(radii.get(&id_c).copied(), Some(2));
    // D has nothing => 0.
    assert_eq!(radii.get(&id_d).copied(), Some(0));
}

#[test]
fn test_blast_radius_per_seed_missing_seed() {
    use std::str::FromStr;

    let graph = BuildGraph::new(1000);
    let phantom =
        DrvId::from_str("/nix/store/00000000000000000000000000000099-phantom.drv").unwrap();
    let radii = graph.blast_radius_per_seed(std::slice::from_ref(&phantom));
    assert_eq!(radii.get(&phantom).copied(), Some(0));
}

#[test]
fn test_clear_failure() {
    let mut graph = BuildGraph::new(1000);

    let drv_a = make_test_drv("aaa", DrvBuildState::Queued);
    let drv_b = make_test_drv("bbb", DrvBuildState::Completed(DrvBuildResult::Failure));

    let id_a = drv_a.drv_path.clone();
    let id_b = drv_b.drv_path.clone();

    graph.insert_node(drv_a);
    graph.insert_node(drv_b);

    graph.add_edge(id_a.clone(), id_b.clone());

    // Propagate failure from B
    graph.propagate_failure(&id_b);

    assert_eq!(
        graph.get_node(&id_a).unwrap().build_state,
        DrvBuildState::TransitiveFailure
    );

    // B now succeeds
    graph.update_state(&id_b, DrvBuildState::Completed(DrvBuildResult::Success));
    let unblocked = graph.clear_failure(&id_b);

    // A should be unblocked
    assert_eq!(unblocked.len(), 1);
    assert!(unblocked.contains(&id_a));
    assert_eq!(
        graph.get_node(&id_a).unwrap().build_state,
        DrvBuildState::Queued
    );
}
