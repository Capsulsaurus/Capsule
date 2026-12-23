use super::*;

const GIB: u64 = 1024 * 1024 * 1024;

#[test]
fn the_default_reserve_is_the_larger_of_a_share_and_a_floor() {
    assert_eq!(FreeSpaceReserve::Default.on(100 * GIB), 4 * GIB);
    assert_eq!(FreeSpaceReserve::Default.on(1000 * GIB), 20 * GIB);
    assert_eq!(FreeSpaceReserve::Bytes(7).on(1000 * GIB), 7);
}

#[test]
fn a_range_that_would_eat_into_the_reserve_is_not_admitted() {
    let volume = Volume {
        total: 100,
        available: 30,
    };
    assert!(FreeSpaceReserve::Bytes(20).admits(volume, 10));
    assert!(!FreeSpaceReserve::Bytes(20).admits(volume, 11));
    assert!(!FreeSpaceReserve::Bytes(u64::MAX).admits(volume, 1));
}

#[test]
fn the_volume_under_a_directory_is_read() {
    let volume = volume(&std::env::temp_dir()).expect("the filesystem answers");
    assert!(volume.total > 0);
    assert!(volume.available <= volume.total);
}
