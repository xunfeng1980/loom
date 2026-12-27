#![cfg(all(feature = "dataset", feature = "jit"))]

use loom_runtime::{
    dataset::{pack, Dataset},
    Cell, HostCatalog, HostPolicy, Program, RunLimits, StreamOptions,
};
use std::io::{Cursor, Read};

const PLAN: &[u8] = include_bytes!("../../../conformance/v1/plans/packets.substrait");
const INPUT: &[u8] = include_bytes!("../../../assets/program-distribution/kaitai/packets.bin");
const PINNED: &[u8] = include_bytes!("../../../assets/foozip/foozip.substrait");
const FOOZIP: &[u8] = include_bytes!("../../../assets/foozip/sample.bin");

fn pack_bytes(plan: &[u8], data: &[u8]) -> loom_runtime::Result<Vec<u8>> {
    let mut stage = Cursor::new(vec![]);
    pack(
        plan,
        Cursor::new(data),
        &mut stage,
        &HostPolicy::portable(),
        &RunLimits::default(),
        None,
    )?;
    Ok(stage.into_inner())
}

fn run(bytes: &[u8], stream: Option<StreamOptions>) -> loom_runtime::Result<Vec<Vec<Cell>>> {
    Dataset::open(bytes)?.run(&HostPolicy::portable(), &RunLimits::default(), stream)
}

#[test]
fn deterministic_standard_tar_preserves_the_plan_and_the_original() {
    let package = pack_bytes(PLAN, INPUT).unwrap();
    assert_eq!(package, pack_bytes(PLAN, INPUT).unwrap());
    let mut tar = tar::Archive::new(package.as_slice());
    let mut entries = tar.entries().unwrap();
    let sums = format!(
        "{}  data.substrait\n{}  data\n",
        blake3::hash(PLAN),
        blake3::hash(INPUT)
    );
    for (path, contents) in [
        ("data.substrait", PLAN),
        ("BLAKE3SUMS", sums.as_bytes()),
        ("data", INPUT),
    ] {
        let mut entry = entries.next().unwrap().unwrap();
        assert!(entry.header().entry_type().is_file());
        assert_eq!(entry.path().unwrap().to_str(), Some(path));
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, contents);
    }
    assert!(entries.next().is_none());

    let sample = Dataset::open(package.as_slice()).unwrap();
    assert!(sample.reusable());
    assert_eq!(sample.input_size(), INPUT.len() as u64);
    let program = sample
        .into_reusable_plan(&HostPolicy::portable(), &RunLimits::default(), None)
        .unwrap();
    let expected = program
        .run(&HostCatalog::new().with_input(INPUT), &RunLimits::default())
        .unwrap();
    assert_eq!(run(&package, None).unwrap(), expected);
    assert_eq!(expected[0][0], Cell::Int(3));
    let options = StreamOptions {
        chunk_bytes: 1,
        ..Default::default()
    };
    assert_eq!(run(&package, Some(options)).unwrap(), expected);
    let mut stage = Cursor::new(vec![]);
    pack(
        PLAN,
        Cursor::new(INPUT),
        &mut stage,
        &HostPolicy::portable(),
        &RunLimits::default(),
        Some(options),
    )
    .unwrap();
    assert_eq!(stage.into_inner(), package);
}

#[test]
fn no_access_to_payload_before_host_admission() {
    let package = pack_bytes(PLAN, INPUT).unwrap();
    let offset = (4 + PLAN.len().div_ceil(512)) * 512;
    let deny = HostPolicy::only(&[]).unwrap();
    let mut source = Cursor::new(package);
    let dataset = Dataset::open(&mut source).unwrap();
    assert_eq!(dataset.plan_bytes(), PLAN);
    assert_eq!(
        dataset
            .run(&deny, &RunLimits::default(), None)
            .unwrap_err()
            .code(),
        "policy_denied"
    );
    assert_eq!(source.position() as usize, offset);
    for stream in [None, Some(StreamOptions::default())] {
        source.set_position(0);
        let limits = RunLimits {
            max_input_bytes: INPUT.len() - 1,
            ..Default::default()
        };
        let err = Dataset::open(&mut source)
            .unwrap()
            .run(&HostPolicy::portable(), &limits, stream)
            .unwrap_err();
        assert_eq!(err.code(), "input_budget");
        assert_eq!(source.position() as usize, offset);
    }
    let mut stage = Cursor::new(vec![]);
    assert!(pack(
        PLAN,
        Cursor::new(INPUT),
        &mut stage,
        &deny,
        &RunLimits::default(),
        None
    )
    .is_err());
    assert!(stage.into_inner().is_empty());
}

#[test]
fn replacement_program_gets_its_own_host_decision_and_verified_bytes() {
    let package = pack_bytes(PLAN, INPUT).unwrap();
    let payload = (4 + PLAN.len().div_ceil(512)) * 512;
    let plan = Program::load(PLAN).unwrap();
    let unrelated = Program::load(include_bytes!("../../../assets/quickstart.substrait")).unwrap();
    let normal = RunLimits::default();
    let small = RunLimits {
        max_input_bytes: INPUT.len() - 1,
        ..Default::default()
    };
    let allow = HostPolicy::portable();
    let deny = HostPolicy::only(&[]).unwrap();
    for (program, policy, limits, code) in [
        (&unrelated, &allow, &normal, "invalid_dataset_input"),
        (&plan, &deny, &normal, "policy_denied"),
        (&plan, &allow, &small, "input_budget"),
    ] {
        let mut reader = Cursor::new(&package);
        let err = Dataset::open(&mut reader)
            .unwrap()
            .run_with(program, policy, limits)
            .unwrap_err();
        assert_eq!(err.code(), code);
        assert_eq!(reader.position() as usize, payload);
    }
    let apply = |data: &[u8], limits: &RunLimits| {
        Dataset::open(data).and_then(|d| d.run_with(&plan, &allow, limits))
    };
    assert_eq!(
        apply(&package, &normal).unwrap(),
        run(&package, None).unwrap()
    );
    let no_steps = RunLimits {
        max_steps: 0,
        ..Default::default()
    };
    assert_eq!(
        apply(&package, &no_steps).unwrap_err().code(),
        "step_budget"
    );
    for position in [payload, payload + INPUT.len(), package.len() - 1] {
        let mut corrupt = package.clone();
        corrupt[position] ^= 1;
        assert!(apply(&corrupt, &normal).is_err());
    }
    assert!(apply(&package[..package.len() - 1], &normal).is_err());
    let mut extra = package;
    extra.push(0);
    assert!(apply(&extra, &normal).is_err());
}

#[test]
fn reject_header_substitutions_corruption_and_truncated_trailers() {
    let bytes = pack_bytes(PLAN, INPUT).unwrap();
    let payload = (4 + PLAN.len().div_ceil(512)) * 512;
    let options = StreamOptions {
        chunk_bytes: 1,
        ..Default::default()
    };
    for cut in [
        0,
        511,
        512,
        payload - 1,
        payload,
        payload + INPUT.len() - 1,
        bytes.len() - 513,
        bytes.len() - 1,
    ] {
        assert!(run(&bytes[..cut], None).is_err());
        assert!(run(&bytes[..cut], Some(options)).is_err());
    }
    for position in [
        0,
        512,
        512 + PLAN.len(),
        payload - 1536,
        payload - 1024,
        payload - 512,
        payload + 7,
        payload + INPUT.len(),
        bytes.len() - 1,
    ] {
        let mut corrupt = bytes.clone();
        corrupt[position] ^= 1;
        assert!(run(&corrupt, None).is_err(), "offset {position}");
        assert!(run(&corrupt, Some(options)).is_err(), "offset {position}");
        let retry = Dataset::open(corrupt.as_slice()).and_then(|d| {
            d.into_reusable_plan(&HostPolicy::portable(), &RunLimits::default(), None)
        });
        assert!(retry.is_err());
    }
    let mut link = bytes.clone();
    let header = tar::Header::from_byte_slice(&link[payload - 512..payload]);
    let mut alternate = header.clone();
    alternate.set_entry_type(tar::EntryType::Symlink);
    alternate.set_link_name("data.substrait").unwrap();
    alternate.set_cksum();
    link[payload - 512..payload].copy_from_slice(alternate.as_bytes());
    assert!(Dataset::open(link.as_slice()).is_err());
    let mut extra = bytes;
    extra.push(0);
    assert!(run(&extra, None).is_err());
    assert!(run(&extra, Some(options)).is_err());
}

#[test]
fn file_pins_survive_transport_and_failures_never_create_a_valid_sample() {
    let package = pack_bytes(PINNED, FOOZIP).unwrap();
    let dataset = Dataset::open(package.as_slice()).unwrap();
    assert!(!dataset.reusable());
    assert!(dataset
        .into_reusable_plan(&HostPolicy::portable(), &RunLimits::default(), None)
        .is_err());
    let expected = [100, 103, 105, 109].map(|x| vec![Cell::Int(x)]);
    assert_eq!(run(&package, None).unwrap(), expected);
    assert!(run(&package, Some(StreamOptions::default())).is_err());
    let mut other = FOOZIP.to_vec();
    other[0] ^= 1;
    assert!(pack_bytes(PINNED, &other).is_err());
    assert!(pack_bytes(PINNED, &other[1..]).is_err());
    assert!(pack_bytes(PLAN, &INPUT[..INPUT.len() - 1]).is_err());
    assert!(pack_bytes(
        include_bytes!("../../../conformance/v1/plans/nullable.substrait"),
        INPUT
    )
    .is_err());
    assert!(pack_bytes(b"no plan", INPUT).is_err());
}
