#![cfg(target_os = "linux")]

//! Alone in its process: other tests reserve large buffers, which are dumped.

mod v8_lane;
use v8_lane::{Lane, MIB};

/// V8 reserves far more for its cages and code ranges than it uses: a core
/// dump leaves the unused parts out.
#[test]
fn unused_reservations_are_not_dumped() {
    let lane = Lane::new(64 * MIB);
    let env = lane.env();
    let maps = std::fs::read_to_string("/proc/self/smaps").unwrap();
    let (mut size, mut cages, mut ranges) = (0, 0, 0);
    for line in maps.lines() {
        if let Some(kib) = line.strip_prefix("Size:") {
            size = kib.trim().trim_end_matches(" kB").parse::<u64>().unwrap() * 1024;
        } else if let Some(flags) = line.strip_prefix("VmFlags:") {
            let has = |flag| flags.split_whitespace().any(|f| f == flag);
            let range = has("ex") && has("wr") && size >= 64 * MIB;
            // V8's C++ heap has a larger reservation for the whole process.
            let cage = size >= 2048 * MIB && size <= 4096 * MIB;
            if range || cage {
                assert!(has("dd"), "{size} unused bytes would be dumped");
            }
            ranges += u32::from(range);
            cages += u32::from(cage);
        }
    }
    assert!(ranges > 0 && cages > 0);
    env.release();
    lane.finish();
}
