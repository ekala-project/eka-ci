//! Tests for platform routing in `system_queue.rs`.

use std::str::FromStr;

use super::*;
use crate::db::model::Drv;
use crate::db::model::build_event::DrvBuildState;
use crate::db::model::drv_id::DrvId;

fn drv(is_fod: bool, prefer_local_build: bool, features: Option<&str>) -> Drv {
    Drv {
        drv_path: DrvId::from_str(&format!("/nix/store/{}-x.drv", "a".repeat(32))).unwrap(),
        system: "x86_64-linux".into(),
        prefer_local_build,
        required_system_features: features.map(str::to_string),
        is_fod,
        build_state: DrvBuildState::Buildable,
        output_size: None,
        closure_size: None,
        pname: None,
        version: None,
        license_json: None,
        maintainers_json: None,
        meta_position: None,
        broken: None,
        insecure: None,
    }
}

fn routes(fod: bool, local: bool, remote: bool) -> (Routes, [mpsc::Receiver<BuildRequest>; 3]) {
    let (f, fr) = mpsc::channel(1);
    let (l, lr) = mpsc::channel(1);
    let (r, rr) = mpsc::channel(1);
    let routes = Routes {
        fod: fod.then_some(f),
        local: local.then_some(l),
        remote: remote.then_some(r),
    };
    (routes, [fr, lr, rr])
}

/// Which route `drv` takes: "fod", "local", "remote" or "none".
fn target(routes: &Routes, drv: &Drv) -> &'static str {
    let Some(tx) = routes.route(drv) else {
        return "none";
    };
    let same = |route: &Option<mpsc::Sender<BuildRequest>>| {
        route.as_ref().is_some_and(|r| r.same_channel(tx))
    };
    match () {
        _ if same(&routes.fod) => "fod",
        _ if same(&routes.local) => "local",
        _ => "remote",
    }
}

#[test]
fn fods_go_to_the_fod_builder_and_the_rest_by_locality() {
    let (all, _rx) = routes(true, true, true);
    assert_eq!(target(&all, &drv(true, false, None)), "fod");
    assert_eq!(target(&all, &drv(false, true, None)), "local");
    assert_eq!(target(&all, &drv(false, false, None)), "remote");

    let (no_remote, _rx) = routes(true, true, false);
    assert_eq!(target(&no_remote, &drv(false, false, None)), "local");

    let (no_local, _rx) = routes(true, false, true);
    assert_eq!(target(&no_local, &drv(false, true, None)), "remote");
}

#[test]
fn without_a_fod_builder_fods_route_like_other_drvs() {
    let (remote_only, _rx) = routes(false, false, true);
    assert_eq!(target(&remote_only, &drv(true, false, None)), "remote");

    let (local_and_remote, _rx) = routes(false, true, true);
    assert_eq!(target(&local_and_remote, &drv(true, true, None)), "local");

    let (fod_only, _rx) = routes(true, false, false);
    assert_eq!(target(&fod_only, &drv(false, false, None)), "none");
}

#[test]
fn feature_sets_need_every_feature_and_one_mandatory_one() {
    let kvm = FeatureSet {
        supported: vec!["kvm".into(), "big-parallel".into()],
        mandatory: vec!["kvm".into()],
    };
    assert!(kvm.can_build(&drv(false, false, Some("kvm"))));
    assert!(kvm.can_build(&drv(false, false, Some("kvm, big-parallel"))));
    assert!(!kvm.can_build(&drv(false, false, Some("big-parallel"))));
    assert!(!kvm.can_build(&drv(false, false, None)));
}
