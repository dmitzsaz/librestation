use super::*;

// Exercise the actual datagram protocol without a radio or a running supplicant.
fn exchange<T>(steps: &[(&str, &str)], action: impl FnOnce(Wpa) -> Result<T>) -> Result<T> {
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
        |w| {
            let never = || -> Result<Option<String>> { panic!("saved networks need no password") };
            w.edit(Op::Connect, "Дом 5G", Secret::Ask(&never))
        },
    )
    .map(|done| assert_eq!(done, Done::Connecting))
    .unwrap();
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
    let aps = exchange(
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
    assert_eq!(
        aps,
        [Ap {
            ssid: "Test".into(),
            signal: -40,
            freq: 5180,
            flags: "[ESS]".into()
        }]
    );
}

const HOME: [(&str, &str); 3] = [
    ("LIST_NETWORKS", "header\n1\tHome\tany\t[CURRENT]\n"),
    ("GET_NETWORK 1 priority", "1"),
    ("LIST_NETWORKS LAST_ID=1", "header\n"),
];

#[test]
fn forgets_any_saved_network_but_the_active_one() {
    let forget = |w: Wpa| w.edit(Op::Forget, "Home", Secret::Given(None));
    let err = exchange(&HOME, forget).unwrap_err();
    assert!(err.to_string().contains("active"));
    let mut steps = HOME.to_vec();
    steps[0].1 = "header\n1\tHome\tany\t\n";
    steps.extend([("REMOVE_NETWORK 1", "OK"), ("SAVE_CONFIG", "OK")]);
    assert_eq!(exchange(&steps, forget).unwrap(), Done::Forgotten);
}

#[test]
fn a_saved_network_takes_no_password() {
    let given = Secret::Given(Some("demo password".into()));
    let err = exchange(&HOME, |w| w.edit(Op::Connect, "Home", given)).unwrap_err();
    assert!(err.to_string().contains("already saved"));
}

#[test]
fn bad_passphrases_never_reach_the_supplicant() {
    for bad in ["short", "with\"quote\nand newline"] {
        let secret = Secret::Given(Some(bad.into()));
        let err = exchange(&HOME, |w| w.edit(Op::Connect, "New", secret)).unwrap_err();
        assert!(err.to_string().contains("passphrase"));
    }
}

#[test]
fn status_survives_a_driver_without_signal_poll() {
    let st = exchange(
        &[
            (
                "STATUS",
                "bssid=x\nfreq=5180\nssid=\\xd0\\x94\nwpa_state=COMPLETED\nip_address=10.0.0.2\nkey_mgmt=SAE",
            ),
            ("SIGNAL_POLL", "FAIL"),
        ],
        |w| w.status(),
    )
    .unwrap();
    assert_eq!(
        (st.ssid.as_deref(), st.freq, st.signal),
        (Some("Д"), Some(5180), None)
    );
    assert_eq!(
        (st.state.as_str(), st.ip.as_deref()),
        ("COMPLETED", Some("10.0.0.2"))
    );
}
