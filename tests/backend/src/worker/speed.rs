use super::*;

#[test]
fn live_speed_tracks_recent_data_and_expires_without_more_events() {
    let start = Instant::now();
    let mut meter = Window {
        start,
        buckets: VecDeque::new(),
    };
    let at = |ms| start + Duration::from_millis(ms);
    meter.record(at(0), 100);
    assert_eq!(meter.speed(at(1)), 100);
    meter.record(at(900), 100);
    assert_eq!(meter.speed(at(1000)), 200);
    assert_eq!(meter.speed(at(2000)), 100);
    for t in [3600000, 3601000, 3602000] {
        meter.record(at(t), 30_000_000);
    }
    assert_eq!(meter.speed(at(3602900)), 30_000_000);
    assert_eq!(meter.speed(at(3603000)), 20_000_000);
    assert_eq!(meter.speed(at(3605000)), 0);
}

#[test]
fn lanes_are_summed_and_reads_do_not_consume_bytes() {
    let meter = ReceiveRate::default();
    let workers: Vec<_> = (0..8)
        .map(|_| {
            let lane = meter.clone();
            std::thread::spawn(move || lane.record(1024))
        })
        .collect();
    for worker in workers {
        worker.join().unwrap();
    }
    assert_eq!(meter.speed(), 8192);
    assert_eq!(meter.speed(), 8192);
    meter.reset();
    assert_eq!(meter.speed(), 0);
    assert_eq!(ReceiveRate::default().speed(), 0);
}
