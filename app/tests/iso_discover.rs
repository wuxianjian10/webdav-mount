//! 隔离验证：自动发现点播软件进程与端口。
//!
//! 不依赖被测程序的运行状态，直接读本机进程表与监听端口。

use webdav_mount::discover;

#[test]
fn report_discovery_result() {
    let rules = discover::MatchRules::default();
    let cands = discover::candidates(&rules);
    println!("=== 候选进程 {} 个 ===", cands.len());
    for c in &cands {
        println!(
            "  pid={} name={} image={} ports={:?}",
            c.pid, c.name, c.image, c.ports
        );
    }

    let found = discover::discover(&[8080], &rules);
    match &found {
        Some(d) => println!("=== DISCOVERED ===\n{}", d.describe()),
        None => println!("=== NOT FOUND ==="),
    }

    // 本机正在跑斗鱼点播影院，必须能识别
    assert!(
        found.is_some(),
        "应能自动识别到斗鱼点播影院的状态接口"
    );
}

#[test]
fn custom_name_and_path_rules_work() {
    let rules = discover::MatchRules {
        extra_names: vec!["斗鱼点播影院".to_string()],
        app_path: String::new(),
    };
    assert!(discover::candidates(&rules)
        .iter()
        .any(|c| c.name.contains("斗鱼点播影院")));

    // 用一个不存在的名字：不应崩溃，也不应误判
    let bogus = discover::MatchRules {
        extra_names: vec!["definitely-not-running-xyz".to_string()],
        app_path: r"C:/nope/nothing".to_string(),
    };
    let _ = discover::candidates(&bogus);
}
