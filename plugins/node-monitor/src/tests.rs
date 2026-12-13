use super::*;
use sample::{Counters, Hardware, Reading, snapshot};
use std::sync::Barrier;

fn call() -> Call {
    Call {
        request_id: "test".into(),
        action: ACTION.into(),
        input: Object::new(),
    }
}

fn reading(a: u64, b: u64) -> Reading {
    let pair = Counters::from([("first".into(), (a, b))]);
    Reading {
        cpu: Ok(pair.clone()),
        memory: Ok((1 << 54, 1)),
        network: Ok(pair.clone()),
        disk: Ok(pair),
    }
}

fn hardware() -> Hardware {
    Hardware {
        model: None,
        modules: Err(anyhow::anyhow!("未提供型号")),
    }
}

#[test]
fn first_sample_keeps_identity_and_exact_bytes_then_uses_actual_interval() {
    let mut first = reading(10, 100);
    let mut next = reading(20, 140);
    first.cpu.as_mut().unwrap().insert("second".into(), (0, 20));
    next.cpu.as_mut().unwrap().insert("second".into(), (30, 80));
    let a = snapshot(&hardware(), None, &first, Duration::ZERO);
    assert_eq!(a["cpu"]["cores"][1]["id"], "second");
    assert!(a["cpu"]["usagePercent"].is_null());
    assert!(a["network"]["receiveBytesPerSecond"].is_null());
    assert!(a["disk"]["writeBytesPerSecond"].is_null());
    assert_eq!(a["memory"]["usedBytes"], "18014398509481983");
    assert!(a["memory"]["modules"].is_null());
    let s = snapshot(
        &hardware(),
        Some(&first),
        &next,
        Duration::from_millis(2500),
    );
    assert_eq!(s["cpu"]["usagePercent"], 60.0);
    assert_eq!(s["cpu"]["cores"][0]["usagePercent"], 75.0);
    assert_eq!(s["cpu"]["cores"][1]["usagePercent"], 50.0);
    assert_eq!(s["network"]["receiveBytesPerSecond"], "4");
    assert_eq!(s["network"]["sendBytesPerSecond"], "16");
    assert_eq!(s["disk"]["readBytesPerSecond"], "4");
    assert_eq!(s["disk"]["writeBytesPerSecond"], "16");
}

#[test]
fn resets_hotplug_gaps_and_zero_are_distinct() {
    let mut old = reading(200, 300);
    let mut now = reading(200, 300);
    let check = |a: &Reading, b: &Reading| snapshot(&hardware(), Some(a), b, INTERVAL);
    assert_eq!(check(&old, &now)["disk"]["readBytesPerSecond"], "0");
    old.network.as_mut().unwrap().insert("nic".into(), (12, 20));
    now.network.as_mut().unwrap().insert("nic".into(), (11, 80));
    now.network
        .as_mut()
        .unwrap()
        .insert("first".into(), (1000, 300));
    now.disk = Ok(Counters::from([("replacement".into(), (9999, 9999))]));
    now.memory = Ok((2, 3));
    let s = check(&old, &now);
    assert!(s["memory"]["usedBytes"].is_null());
    assert!(s["cpu"]["usagePercent"].is_null());
    assert!(s["network"]["receiveBytesPerSecond"].is_null());
    assert!(s["disk"]["readBytesPerSecond"].is_null());
    now.disk = Err(anyhow::anyhow!("无计数器"));
    let next = reading(500, 600);
    assert!(check(&now, &next)["disk"]["writeBytesPerSecond"].is_null());
    assert_eq!(
        check(&next, &reading(500, 700))["disk"]["writeBytesPerSecond"],
        "50"
    );
    assert!(
        snapshot(&hardware(), Some(&old), &next, Duration::ZERO)["disk"]["readBytesPerSecond"]
            .is_null()
    );
}

#[test]
fn smbios_ignores_empty_slots_unknown_parts_and_serial_numbers() -> Result<()> {
    let mut row = vec![0; 0x22];
    row[0] = 17;
    row[1] = 0x22;
    row[0x12] = 0x22;
    row[0x18] = 1;
    row[0x1a] = 2;
    row[0x15..0x17].copy_from_slice(&5600u16.to_le_bytes());
    row[0x20..0x22].copy_from_slice(&4800u16.to_le_bytes());
    let mut table = row.clone();
    table.extend([0, 0]);
    row[0x0c..0x0e].copy_from_slice(&0x7fffu16.to_le_bytes());
    row[0x1c..0x20].copy_from_slice(&65536u32.to_le_bytes());
    table.extend(&row);
    table.extend(b"serial-secret\0  DIMM-X  \0\0");
    table.extend(&row);
    table.extend(b"another-secret\0Unknown\0\0");
    row[0x1a] = row[0x18];
    table.extend(row);
    table.extend(b"aliased-secret\0\0");
    let m = hardware::modules(&table)?;
    assert_eq!(m.len(), 3);
    assert_eq!(
        m[0],
        json!({"partNumber":"DIMM-X","capacityBytes":"68719476736","type":"DDR5","speedMTs":5600,"configuredSpeedMTs":4800})
    );
    assert!(m[1]["partNumber"].is_null());
    assert!(!json!(m).to_string().contains("secret"));
    table.pop();
    assert!(hardware::modules(&table).is_err());
    assert!(hardware::modules(&[17, 0, 0, 0]).is_err());
    Ok(())
}

#[test]
fn discovery_empty_input_and_new_generation() {
    let schema = action();
    assert_eq!(schema.name, ACTION);
    assert_eq!(schema.input_schema["additionalProperties"], false);
    let initial = Latest::waiting();
    let response = initial.invoke(call()).ok().unwrap();
    assert_eq!(response["state"], "waiting");
    assert_eq!(response["sequence"], "0");
    assert!(response["ageMs"].is_null());
    assert_ne!(
        response["sampleGeneration"],
        Latest::waiting().value["sampleGeneration"]
    );
    let mut bad = call();
    bad.input.insert("nodeId".into(), json!("other"));
    assert!(matches!(
        initial.invoke(bad).unwrap_err().code,
        gsm_plugin_sdk::CallCode::InvalidArgument
    ));
}

#[test]
fn concurrent_readers_never_mix_samples_or_nodes() {
    let (tx, rx) = watch::channel(Latest::waiting());
    let other = Latest::waiting();
    let generation = rx.borrow().value["sampleGeneration"].clone();
    let barrier = Barrier::new(3);
    thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| {
                let mut observations = Vec::new();
                for _ in 0..100 {
                    barrier.wait();
                    observations.push(rx.borrow().invoke(call()));
                    barrier.wait();
                }
                for observed in observations {
                    let current = observed.ok().unwrap();
                    assert_eq!(current["sampleGeneration"], generation);
                    assert_ne!(other.value["sampleGeneration"], generation);
                    if current["state"] != "waiting" {
                        assert_eq!(current["sequence"], current["memory"]["totalBytes"]);
                        assert!(current["ageMs"].is_number());
                    }
                }
            });
        }
        for i in 1..=100 {
            barrier.wait();
            tx.send_replace(Latest {
                at: Some(Instant::now()),
                value: json!({"state":"sampled", "sampleGeneration":generation,
                    "sequence":i.to_string(),"memory":{"totalBytes":i.to_string()}}),
            });
            barrier.wait();
        }
    });
    assert_eq!(other.value["sequence"], "0");
    assert_eq!(rx.borrow().value["sequence"], "100");
}

#[test]
#[ignore = "仅用于具有硬件网卡及磁盘性能计数器的本机只读检查"]
fn local_sampler_reads_two_snapshots_and_stops() -> Result<()> {
    let (tx, mut rx) = watch::channel(Latest::waiting());
    let (stop, shutdown) = mpsc::channel();
    let worker = thread::spawn(move || collect(tx, shutdown));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?;
    let result = runtime.block_on(async {
        tokio::time::timeout(
            Duration::from_secs(15),
            rx.wait_for(|s| s.value["sequence"] == "2"),
        )
        .await
        .map(|v| v.map(|s| s.value.clone()))
    });
    drop(stop);
    worker.join().unwrap();
    let s = result??;
    assert!(s["cpu"]["model"].is_string());
    assert!(
        s["cpu"]["usagePercent"]
            .as_f64()
            .is_some_and(|pct| (0.0..=100.0).contains(&pct)),
        "CPU：{}",
        s["issues"]
    );
    assert!(s["cpu"]["cores"].as_array().unwrap().len() >= thread::available_parallelism()?.get());
    assert!(s["memory"]["totalBytes"].is_string());
    assert!(
        s["network"]["receiveBytesPerSecond"].is_string(),
        "网络：{}",
        s["issues"]
    );
    assert!(
        s["disk"]["writeBytesPerSecond"].is_string(),
        "磁盘：{}",
        s["issues"]
    );
    Ok(())
}
