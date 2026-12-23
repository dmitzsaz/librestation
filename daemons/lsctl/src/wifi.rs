//! `lsctl wifi`: the terminal side of `ls-wifi`.
use ls_wifi::{Done, Op, Result, Secret, Wpa};
use std::io::{self, IsTerminal};
use std::time::Duration;

const HELP: &str = "\
lsctl wifi [status | list | scan]
lsctl wifi connect SSID [--open | --password-stdin]
lsctl wifi save SSID [--open | --password-stdin]
lsctl wifi forget SSID

Connect saves and prefers this network. It requests reassociation immediately
and may disconnect SSH. Save only adds the network for automatic connection.
Saved networks reuse their credentials. New WPA2/WPA3 networks prompt privately.
For scripts pipe one password line with --password-stdin. Use --open for open Wi-Fi.";

fn prompt() -> Result<Option<String>> {
    if !io::stdin().is_terminal() {
        return Err("use a terminal, pipe --password-stdin or specify --open".into());
    }
    Ok(Some(rpassword::prompt_password("Wi-Fi password: ")?))
}

fn secret(option: Option<&str>) -> Result<Secret<'static>> {
    match option {
        None => Ok(Secret::Ask(&prompt)),
        Some("--open") => Ok(Secret::Given(None)),
        Some("--password-stdin") if !io::stdin().is_terminal() => {
            let mut line = String::new();
            io::stdin().read_line(&mut line)?;
            Ok(Secret::Given(Some(
                line.trim_end_matches(['\r', '\n']).to_owned(),
            )))
        }
        _ => Err("use a terminal, pipe --password-stdin or specify --open".into()),
    }
}

pub fn run(args: &[String]) -> Result<()> {
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    let read = |secs| Wpa::open(false, Duration::from_secs(secs));
    let (op, name, option) = match args.as_slice() {
        ["--help" | "-h" | "help"] => {
            println!("{HELP}");
            return Ok(());
        }
        [] | ["status"] => {
            let st = read(3)?.status()?;
            for (key, value) in [
                ("freq", st.freq.map(|f| f.to_string())),
                ("ssid", st.ssid.map(|s| format!("{s:?}"))),
                ("key_mgmt", st.key_mgmt),
                ("wpa_state", Some(st.state)),
                ("ip_address", st.ip),
                ("signal", st.signal.map(|s| s.to_string())),
            ] {
                if let Some(value) = value {
                    println!("{key}={value}");
                }
            }
            return Ok(());
        }
        ["list"] => {
            println!(" ID  Priority  SSID");
            for n in read(3)?.networks()? {
                println!("{:>3}  {:>8}  {:?} {}", n.id, n.priority, n.name, n.flags);
            }
            return Ok(());
        }
        ["scan"] => {
            println!(" dBm   MHz  SSID / Security");
            for ap in read(15)?.scan()? {
                println!(
                    "{:>4} {:>5}  {:?}  {}",
                    ap.signal, ap.freq, ap.ssid, ap.flags
                );
            }
            return Ok(());
        }
        ["forget", name] => (Op::Forget, *name, None),
        ["connect", name, rest @ ..] if rest.len() < 2 => (Op::Connect, *name, rest.first()),
        ["save", name, rest @ ..] if rest.len() < 2 => (Op::Save, *name, rest.first()),
        _ => return Err(HELP.into()),
    };
    if option.is_some_and(|o| !matches!(*o, "--open" | "--password-stdin")) {
        return Err(HELP.into());
    }
    let wpa = Wpa::open(true, Duration::from_secs(3))?;
    match wpa.edit(op, name, secret(option.copied())?)? {
        Done::Saved => println!("Saved {name:?}"),
        Done::Connecting => println!("Saved {name:?}, connection requested"),
        Done::Current => println!("{name:?} is already current"),
        Done::Forgotten => println!("Forgot {name:?}"),
    }
    Ok(())
}
