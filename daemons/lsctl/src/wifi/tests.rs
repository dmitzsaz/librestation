use super::*;

// Exercise the actual datagram protocol without a radio or a running supplicant.
fn exchange(steps: &[(&str, &str)], action: impl FnOnce(Wpa) -> Result<()>) -> Result<()> {
    let (client, server) = UnixDatagram::pair()?;
    for socket in [&client, &server] {
        socket.set_read_timeout(Some(Duration::from_secs(2)))?;
    }
    std::thread::scope(|scope| {
        scope.spawn(move || {
            for &(command, reply) in steps {
                assert_eq!(Wpa(server.try_clone().unwrap()).recv().unwrap(), command);
                for line in reply.split('|') {
                    server.send(line.as_bytes()).unwrap();
                }
            }
        });
        action(Wpa(client))
    })
}

#[test]
fn connect_prefers_one_of_three_and_keeps_the_others_enabled() {
    exchange(
        &[
            ("LIST_NETWORKS", "header\n0\tHome\tany\t[CURRENT]\n1\tOther\tany\t\n2\t\\xd0\\x94\\xd0\\xbe\\xd0\\xbc 5G\tany\t[DISABLED]\n"),
            ("GET_NETWORK 0 priority", "-999"),
            ("GET_NETWORK 1 priority", "0"),
            ("GET_NETWORK 2 priority", "0"),
            ("LIST_NETWORKS LAST_ID=2", "header\n"),
            ("SET_NETWORK 2 priority 1", "OK"),
            ("ENABLE_NETWORK 2 no-connect", "OK"),
            ("SAVE_CONFIG", "OK"),
            ("REASSOCIATE", "OK"),
        ],
        |w| w.run("connect", &["connect".into(), "Дом 5G".into()]),
    ).unwrap();
}

#[test]
fn save_enables_without_switching_and_cleans_up_rejected_profiles() {
    let mut steps = vec![
        ("ADD_NETWORK", "3"),
        ("SET_NETWORK 3 ssid 41202242", "OK"),
        ("SET_NETWORK 3 scan_ssid 1", "OK"),
        ("SET_NETWORK 3 key_mgmt WPA-PSK SAE", "OK"),
        ("SET_NETWORK 3 ieee80211w 1", "OK"),
        ("SET_NETWORK 3 psk \"demo password\"", "FAIL"),
        ("REMOVE_NETWORK 3", "OK"),
    ];
    let save = |w: Wpa| w.add("A \"B", Some("demo password".into()), -1);
    let error = exchange(&steps, save).unwrap_err().to_string();
    assert!(error.contains("SET_NETWORK") && !error.contains("demo password"));
    steps.pop();
    steps.last_mut().unwrap().1 = "OK";
    steps.extend([
        ("SET_NETWORK 3 priority -1", "OK"),
        ("ENABLE_NETWORK 3 no-connect", "OK"),
        ("SAVE_CONFIG", "OK"),
    ]);
    exchange(&steps, save).unwrap();
}

#[test]
fn scan_only_and_wait_for_fresh_results() {
    exchange(
        &[
            ("ATTACH", "OK"),
            (
                "SCAN TYPE=ONLY",
                "<3>CTRL-EVENT-SCAN-STARTED|OK|<3>CTRL-EVENT-SCAN-RESULTS",
            ),
            ("DETACH", "OK"),
            (
                "SCAN_RESULTS",
                "header\n00:00:00:00:00:00\t5180\t-40\t[ESS]\tTest\n",
            ),
        ],
        |w| w.scan(),
    )
    .unwrap();
}

#[test]
fn refuse_forgetting_the_active_network() {
    let home = Network {
        id: 1,
        name: "Home".into(),
        priority: 1,
        flags: "[CURRENT]".into(),
    };
    let err = exchange(&[], |w| w.edit("forget", "Home", None, &[home])).unwrap_err();
    assert!(err.to_string().contains("active"));
}
