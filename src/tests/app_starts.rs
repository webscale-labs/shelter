//! Starts, stops and places of apps ([`crate::server::site_apps`]) without a database or virtual machines.
//! The clock stands still and moves on when all wait.

use std::sync::Arc;
use std::time::Duration;

use shelter_effects::app::{App, AppEnd};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::time::{Instant, sleep};

use super::fake_apps::{Behaviour, FakeApps};
use crate::server::app_access::Version;
use crate::server::background::{Background, Signals};
use crate::server::site_apps::{AppConnection, AppPhase, Apps, Deployed, Unavailable};
use crate::server::storage::ProjectId;

const SECOND: Duration = Duration::from_secs(1);
const MINUTE: Duration = Duration::from_secs(60);
/// Longer than an app may take to stop.
const STOPPED: Duration = Duration::from_secs(30);

struct Server {
    apps: Apps,
    host: Arc<FakeApps>,
    background: Background,
}

fn server(places: usize) -> Server {
    let (host, background) = (FakeApps::new(), Background::default());
    let apps = Apps::new("x86_64-linux", places, host.clone(), background.clone());
    apps.spawn_checks();
    Server {
        apps,
        host,
        background,
    }
}

fn app() -> App {
    App {
        command: vec!["bin/app".into()],
        port: 8080,
        health: None,
        secrets: Default::default(),
        hosts: Default::default(),
        data: false,
        try_network: false,
    }
}

/// An app that is only tried.
fn trunk() -> Version {
    Version::Trunk {
        project: Default::default(),
        commit: "commit".into(),
    }
}

/// The deployment `id` of the project `project`.
fn deployed(id: i64, project: u8, preview: bool) -> Deployed {
    Deployed {
        id,
        project: ProjectId::from_bytes(&[project; 16]).unwrap(),
        preview,
        nar_id: "nar".into(),
        package: format!("/nix/store/{id}"),
        app: app(),
    }
}

fn production(id: i64) -> Deployed {
    deployed(id, u8::try_from(id).unwrap(), false)
}

impl Server {
    async fn open(&self, app: &Deployed) -> Result<AppConnection, Unavailable> {
        self.apps.open(app, Instant::now() + 90 * SECOND).await
    }

    async fn visit(&self, app: &Deployed) {
        self.open(app).await.unwrap();
    }

    /// The deployments whose apps have a machine.
    fn running(&self) -> Vec<String> {
        let vms = self.host.vms.lock();
        let there = vms.iter().filter(|vm| vm.is_there());
        let mut ids: Vec<String> = there
            .map(|vm| vm.package.trim_start_matches("/nix/store/").to_owned())
            .collect();
        ids.sort();
        ids
    }

    fn behave(&self, behaviour: Behaviour) {
        self.host.behave(behaviour);
    }

    fn retry_after(result: Result<AppConnection, Unavailable>) -> u64 {
        match result.err() {
            Some(Unavailable::Failed { retry_after }) => retry_after.as_secs_f64().round() as u64,
            other => panic!("{other:?}"),
        }
    }
}

#[tokio::test(start_paused = true)]
async fn many_visitors_share_one_start_that_goes_on_without_them() {
    let s = Arc::new(server(2));
    s.behave(Behaviour {
        boot: 5 * SECOND,
        ..Behaviour::default()
    });
    sleep(MINUTE).await;
    assert_eq!(s.host.starts(), 0);
    let app = production(1);
    let early = s.apps.open(&app, Instant::now() + 3 * SECOND).await;
    assert_eq!(early.err(), Some(Unavailable::Starting));
    // Nobody waits now.
    sleep(SECOND).await;
    let visitors: Vec<_> = (0..50)
        .map(|_| {
            let (s, app) = (s.clone(), app.clone());
            tokio::spawn(async move { s.open(&app).await.unwrap() })
        })
        .collect();
    let started = Instant::now();
    let mut connections = Vec::new();
    for visitor in visitors {
        connections.push(visitor.await.unwrap());
    }
    assert_eq!(started.elapsed().as_secs(), 1);
    assert_eq!((s.host.starts(), s.host.machines.most()), (1, 1));

    // Each has a connection of its own.
    connections.push(s.open(&app).await.unwrap());
    let last = &mut connections[50];
    last.write_all(b"ping").await.unwrap();
    let mut client = s.host.last().clients.lock().pop().unwrap();
    let mut got = [0; 4];
    client.read_exact(&mut got).await.unwrap();
    assert_eq!(&got, b"ping");
    client.write_all(b"pong").await.unwrap();
    last.read_exact(&mut got).await.unwrap();
    assert_eq!(&got, b"pong");

    // A visitor who leaves at once, before anything runs.
    let other = production(2);
    let left = tokio::time::timeout(SECOND, s.open(&other)).await;
    assert!(left.is_err());
    sleep(10 * SECOND).await;
    assert_eq!(s.running(), ["1", "2"]);
}

#[tokio::test(start_paused = true)]
async fn only_bytes_keep_an_app_running() {
    let s = server(1);
    let app = production(1);
    let mut connection = s.open(&app).await.unwrap();
    for _ in 0..3 {
        sleep(14 * MINUTE).await;
        connection.write_all(b"x").await.unwrap();
    }
    sleep(14 * MINUTE).await;
    let vm = s.host.last();
    let mut client = vm.clients.lock().pop().unwrap();
    client.write_all(b"x").await.unwrap();
    connection.read_u8().await.unwrap();
    sleep(14 * MINUTE).await;
    assert!(vm.is_there());
    // The connection is still open, but says nothing.
    sleep(MINUTE + STOPPED).await;
    assert!(!vm.is_there());
    let error = connection.read_u8().await.unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::ConnectionReset);
    // Nothing starts it but a visitor, who doesn't wait for a pause.
    sleep(60 * MINUTE).await;
    assert_eq!(s.host.starts(), 1);
    s.visit(&app).await;
    assert_eq!(s.host.starts(), 2);
    assert_eq!(s.host.machines.most(), 1);
}

#[tokio::test(start_paused = true)]
async fn an_app_stops_once_its_deployment_is_offline() {
    let s = server(3);
    let (old, new) = (deployed(1, 1, false), deployed(2, 1, false));
    s.host.only_online(&[1]);
    let mut request = s.open(&old).await.unwrap();
    s.behave(Behaviour {
        stop: 4 * SECOND,
        ..Behaviour::default()
    });
    s.host.only_online(&[2]);
    // It gets no new requests, but may answer the open one.
    let deployed = Instant::now();
    sleep(6 * SECOND).await;
    assert_eq!(s.open(&old).await.err(), Some(Unavailable::Starting));
    s.visit(&new).await;
    assert_eq!(s.running(), ["1", "2"]);
    request.write_all(b"x").await.unwrap();
    drop(request);
    sleep(SECOND).await;
    assert_eq!(s.running(), ["2"]);

    // Nor does a request without end keep it for longer than ten seconds.
    let _endless = s.open(&new).await.unwrap();
    s.host.only_online(&[1]);
    // A rollback starts the old one again, also while the other one stops.
    s.visit(&old).await;
    sleep(12 * SECOND).await;
    assert_eq!(s.running().len(), 2, "{:?}", deployed.elapsed());
    sleep(8 * SECOND).await;
    assert_eq!(s.running(), ["1"]);
    assert_eq!(s.host.starts(), 3);

    // One that goes offline while it starts doesn't get far, and is no failure.
    s.behave(Behaviour {
        boot: 60 * SECOND,
        ..Behaviour::default()
    });
    s.host.only_online(&[1, 3]);
    let third = production(3);
    let (gone, ()) = tokio::join!(s.open(&third), async {
        sleep(2 * SECOND).await;
        s.host.only_online(&[1]);
    });
    assert_eq!(gone.err(), Some(Unavailable::Starting));
    assert_eq!(s.running(), ["1"]);
    assert_eq!(s.host.machines.now(), 1);
    assert_eq!(s.host.starts(), 3);
}

#[tokio::test(start_paused = true)]
async fn an_app_that_fails_pauses_for_longer_each_time() {
    let s = server(1);
    let app = production(1);
    // It runs, and ends by itself, also with code 0.
    let mut request = s.open(&app).await.unwrap();
    let vm = s.host.last();
    vm.print("bye");
    vm.end(AppEnd::Exited(0));
    let error = request.read_u8().await.unwrap_err();
    assert!(
        matches!(
            error.kind(),
            std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::UnexpectedEof
        ),
        "{error}"
    );
    sleep(Duration::ZERO).await;
    assert_eq!(Server::retry_after(s.open(&app).await), 2);
    assert!(!vm.is_there());
    let log = s.apps.log(1).unwrap();
    assert!(log.contains("bye\n["), "{log}");
    assert!(log.ends_with("The program ended with code 0.\n"), "{log}");

    let failures = [
        Behaviour {
            broken: true,
            ..Behaviour::default()
        },
        Behaviour {
            ends: Some(AppEnd::Exited(1)),
            ..Behaviour::default()
        },
        Behaviour {
            ends: Some(AppEnd::Killed(9)),
            ..Behaviour::default()
        },
    ];
    let pauses = [2, 4, 8, 16, 32, 64, 128, 256, 300, 300];
    for (index, pause) in pauses.into_iter().enumerate() {
        let left = Server::retry_after(s.open(&app).await);
        assert_eq!(left, pause, "{index}");
        // Not by itself.
        let starts = s.host.starts();
        sleep(Duration::from_secs(pause) - SECOND / 2).await;
        assert_eq!(Server::retry_after(s.open(&app).await), 1);
        assert_eq!(s.host.starts(), starts);
        sleep(SECOND).await;
        s.behave(failures[index % 3].clone());
        let failed = s.open(&app).await;
        assert!(matches!(failed.err(), Some(Unavailable::Failed { .. })));
        assert_eq!(s.host.machines.now(), 0);
    }
    let log = s.apps.log(1).unwrap();
    for line in [
        "Shelter could not start the app.",
        "The program ended with code 1 before it answered.",
        "The program was killed. It may have used more than 512 MiB.",
    ] {
        assert!(log.contains(line), "{line} is not in {log}");
    }

    // Ten minutes later, none of that counts.
    sleep(10 * MINUTE).await;
    let failed = s.open(&app).await;
    assert_eq!(Server::retry_after(failed), 2);

    // Nothing answers in 90 seconds. The machine goes, too.
    sleep(2 * SECOND).await;
    s.behave(Behaviour {
        deaf: true,
        ..Behaviour::default()
    });
    let started = Instant::now();
    let later = Instant::now() + 100 * SECOND;
    let failed = s.apps.open(&app, later).await;
    assert_eq!(Server::retry_after(failed), 4);
    assert_eq!(started.elapsed().as_secs(), 90);
    let log = s.apps.log(1).unwrap();
    assert!(
        log.ends_with("Nothing answered on port 8080 within 90 seconds.\n"),
        "{log}"
    );
    sleep(SECOND).await;
    assert_eq!(s.host.machines.now(), 0);
}

#[tokio::test(start_paused = true)]
async fn an_app_that_nobody_uses_makes_room_previews_first() {
    let s = server(4);
    let previews = [deployed(11, 11, true), deployed(12, 12, true)];
    s.visit(&production(1)).await;
    sleep(SECOND).await;
    s.visit(&production(2)).await;
    for preview in &previews {
        sleep(SECOND).await;
        s.visit(preview).await;
    }
    assert_eq!(s.running(), ["1", "11", "12", "2"]);
    // The previews go first, although others are idle for longer.
    s.visit(&production(3)).await;
    assert_eq!(s.running(), ["1", "12", "2", "3"]);
    // One with an open request stays.
    let open = s.open(&previews[1]).await.unwrap();
    s.visit(&production(4)).await;
    assert_eq!(s.running(), ["12", "2", "3", "4"]);
    let mut held = vec![open];
    for id in 2..=4 {
        held.push(s.open(&production(id)).await.unwrap());
    }
    let refused = s.open(&production(5)).await;
    assert_eq!(refused.err(), Some(Unavailable::NoPlace));
    assert_eq!(s.running(), ["12", "2", "3", "4"]);
    // That is no failure: it starts as soon as there is a place.
    held.pop();
    s.visit(&production(5)).await;
    assert_eq!(s.running(), ["12", "2", "3", "5"]);
    assert_eq!(s.host.machines.most(), 4);
}

#[tokio::test(start_paused = true)]
async fn previews_have_half_of_the_places_and_two_for_each_project() {
    let s = server(6);
    // A preview takes the place of another one of its project, not of others.
    let of_one: Vec<Deployed> = (1..=3).map(|id| deployed(id, 1, true)).collect();
    s.visit(&deployed(9, 9, true)).await;
    for preview in &of_one {
        sleep(SECOND).await;
        s.visit(preview).await;
    }
    assert_eq!(s.running(), ["2", "3", "9"]);
    let held = (s.open(&of_one[1]).await, s.open(&of_one[2]).await);
    let refused = s.open(&of_one[0]).await;
    assert_eq!(refused.err(), Some(Unavailable::NoPlace));
    // All previews together have three places.
    s.visit(&deployed(8, 8, true)).await;
    assert_eq!(s.running(), ["2", "3", "8"]);
    let other = s.open(&deployed(8, 8, true)).await.unwrap();
    let refused = s.open(&deployed(7, 7, true)).await;
    assert_eq!(refused.err(), Some(Unavailable::NoPlace));
    drop((held, other));

    // A preview never stops production, however long that is idle.
    let s = server(2);
    s.visit(&production(1)).await;
    s.visit(&production(2)).await;
    sleep(MINUTE).await;
    let refused = s.open(&deployed(3, 3, true)).await;
    assert_eq!(refused.err(), Some(Unavailable::NoPlace));
    assert_eq!(s.running(), ["1", "2"]);

    // Of one place, a preview may have that one.
    let s = server(1);
    s.visit(&deployed(3, 3, true)).await;
    s.visit(&production(1)).await;
    assert_eq!(s.running(), ["1"]);
}

#[tokio::test(start_paused = true)]
async fn the_old_app_of_a_deploy_goes_before_others() {
    let s = server(2);
    s.behave(Behaviour {
        stop: 3 * SECOND,
        ..Behaviour::default()
    });
    s.host.only_online(&[1, 2]);
    s.visit(&production(2)).await;
    sleep(SECOND).await;
    // Used last, and still in use.
    let old = s.open(&deployed(1, 1, false)).await.unwrap();
    s.host.only_online(&[2, 3]);
    let started = Instant::now();
    s.visit(&deployed(3, 1, false)).await;
    assert_eq!(s.running(), ["2", "3"]);
    assert_eq!(started.elapsed().as_secs(), 13);
    assert_eq!(s.host.machines.most(), 2);
    drop(old);
}

#[tokio::test(start_paused = true)]
async fn two_apps_start_at_once() {
    let s = server(5);
    s.behave(Behaviour {
        boot: 10 * SECOND,
        ..Behaviour::default()
    });
    let started = Instant::now();
    let apps: Vec<Deployed> = (1..=5).map(production).collect();
    let opened = futures::future::join_all(apps.iter().map(|app| s.open(app))).await;
    assert!(opened.iter().all(Result::is_ok));
    assert_eq!(started.elapsed().as_secs(), 30);
    assert_eq!(s.host.machines.most_booting(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_new_app_is_tried_and_stopped() {
    let s = server(1);
    let project = ProjectId::from_bytes(&[1; 16]).unwrap();
    let sent = std::path::Path::new("closure");
    let try_out = async || {
        s.apps
            .try_out(project, &trunk(), &app(), "/nix/store/x", sent)
            .await
    };
    assert_eq!(try_out().await, Ok(()));
    let vm = s.host.last();
    assert!(vm.tried && !vm.is_there());

    s.behave(Behaviour {
        prints: "no database\n",
        ends: Some(AppEnd::Exited(1)),
        ..Behaviour::default()
    });
    let why = "The program ended with code 1 before it answered.\nno database";
    assert_eq!(try_out().await, Err(why.to_owned()));
    assert_eq!(s.host.machines.now(), 0);
    s.behave(Behaviour {
        broken: true,
        ..Behaviour::default()
    });
    let why = "Shelter could not start the app.";
    assert_eq!(try_out().await, Err(why.to_owned()));

    // Without a place in 30 seconds, it isn't tried. It takes that of an idle app.
    let starts = s.host.starts();
    s.behave(Behaviour::default());
    let used = s.open(&production(1)).await.unwrap();
    let started = Instant::now();
    assert_eq!(try_out().await, Ok(()));
    assert_eq!(started.elapsed().as_secs(), 30);
    assert_eq!(s.host.starts(), starts + 1);
    let (tried, ()) = tokio::join!(try_out(), async {
        sleep(20 * SECOND).await;
        drop(used);
    });
    assert_eq!(tried, Ok(()));
    assert_eq!(s.host.starts(), starts + 2);
    // Nor does a try that its caller gives up keep a place or a machine.
    s.behave(Behaviour {
        deaf: true,
        ..Behaviour::default()
    });
    assert!(tokio::time::timeout(SECOND, try_out()).await.is_err());
    assert_eq!(s.host.machines.now(), 0);
    s.behave(Behaviour::default());
    s.visit(&production(1)).await;
}

#[tokio::test(start_paused = true)]
async fn the_log_keeps_the_newest_output() {
    let s = server(1);
    let app = production(1);
    let open = s.open(&app).await.unwrap();
    let vm = s.host.last();
    vm.print(&"old\n".repeat(64 << 10));
    vm.print("\u{1b}[2Jnew\n");
    sleep(SECOND).await;
    let log = s.apps.log(1).unwrap();
    assert_eq!(log.len(), 256 << 10);
    assert!(log.ends_with("old\n\u{1b}[2Jnew\n"));

    // Those of the last 32 apps that ran.
    drop(open);
    for id in 2..=34 {
        s.visit(&production(id)).await;
        sleep(SECOND).await;
    }
    sleep(STOPPED).await;
    assert_eq!(s.apps.log(1), None);
    assert!((2..=34).all(|id| s.apps.log(id).is_some_and(|log| !log.is_empty())));
}

#[tokio::test(start_paused = true)]
async fn programs_that_never_answer_keep_no_other_from_starting() {
    let s = Arc::new(server(8));
    s.behave(Behaviour {
        deaf: true,
        ..Behaviour::default()
    });
    for id in [1, 2] {
        let deaf = deployed(id, 1, true);
        let opened = s.apps.open(&deaf, Instant::now() + SECOND);
        assert_eq!(opened.await.err(), Some(Unavailable::Starting));
    }
    s.behave(Behaviour::default());
    let started = Instant::now();
    s.visit(&production(3)).await;
    s.behave(Behaviour {
        ends: Some(AppEnd::Exited(1)),
        ..Behaviour::default()
    });
    let project = ProjectId::from_bytes(&[4; 16]).unwrap();
    let sent = std::path::Path::new("closure");
    let tried = s
        .apps
        .try_out(project, &trunk(), &app(), "/nix/store/x", sent)
        .await;
    assert!(tried.is_err());
    assert_eq!(started.elapsed().as_secs(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_place_goes_to_whom_it_was_made_free_for() {
    let s = server(2);
    s.behave(Behaviour {
        stop: 2 * SECOND,
        ..Behaviour::default()
    });
    let _used = s.open(&production(1)).await.unwrap();
    s.visit(&production(2)).await;
    let (third, preview) = (production(3), deployed(4, 4, true));
    let (first, second) = tokio::join!(s.open(&third), async {
        sleep(SECOND).await;
        s.open(&preview).await
    });
    assert!(first.is_ok());
    assert_eq!(second.err(), Some(Unavailable::NoPlace));
}

#[tokio::test(start_paused = true)]
async fn a_start_that_panics_is_over() {
    let s = server(1);
    s.behave(Behaviour {
        panics: true,
        ..Behaviour::default()
    });
    let app = production(1);
    assert_eq!(s.open(&app).await.err(), Some(Unavailable::Starting));
    s.behave(Behaviour::default());
    s.visit(&app).await;
}

#[tokio::test(start_paused = true)]
async fn apps_without_a_place_take_no_log_from_others() {
    let s = server(1);
    let app = production(1);
    let _request = s.open(&app).await.unwrap();
    s.host.last().end(AppEnd::Exited(101));
    sleep(SECOND).await;
    let _busy = s.open(&production(2)).await.unwrap();
    for id in 100..140 {
        let refused = s.open(&deployed(id, 3, true)).await;
        assert_eq!(refused.err(), Some(Unavailable::NoPlace));
    }
    sleep(STOPPED).await;
    assert!(s.apps.log(1).unwrap().contains("ended with code 101"));
}

/// An effect keeps the port open after the signal, for up to `--shutdown-secs`.
#[tokio::test(start_paused = true)]
async fn an_app_goes_offline_while_the_server_waits_for_an_effect() {
    let s = server(1);
    let _open = s.open(&production(1)).await.unwrap();
    s.background.spawn_effects(sleep(10 * MINUTE));
    s.background.stop();
    sleep(SECOND).await;
    s.host.only_online(&[]);
    sleep(20 * SECOND).await;
    assert_eq!(s.host.machines.now(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_restart_stops_an_app_and_ends_its_pause() {
    let s = server(1);
    let app = production(1);
    let status = || {
        let status = s.apps.status(1);
        (status.state, status.reason)
    };
    assert_eq!(s.apps.status(1).since, None);
    assert_eq!(status(), (AppPhase::Asleep, None));
    s.apps.restart(1);
    s.visit(&app).await;
    assert_eq!(status(), (AppPhase::Running, None));
    s.apps.restart(1);
    assert_eq!(status(), (AppPhase::Asleep, None));
    s.behave(Behaviour {
        boot: 2 * SECOND,
        ends: Some(AppEnd::Exited(1)),
        ..Behaviour::default()
    });
    for _ in 0..2 {
        let early = s.apps.open(&app, Instant::now() + SECOND).await;
        assert_eq!(early.err(), Some(Unavailable::Starting));
        assert_eq!(status(), (AppPhase::Starting, None));
        sleep(2 * SECOND).await;
        let why = "The program ended with code 1 before it answered.";
        assert_eq!(status(), (AppPhase::Failed, Some(why.to_owned())));
        assert_eq!(Server::retry_after(s.open(&app).await), 1);
        // Without it, the next pause had twice the length.
        s.apps.restart(1);
        assert_eq!(status(), (AppPhase::Asleep, None));
    }
    s.behave(Behaviour::default());
    s.visit(&app).await;
    assert_eq!(status(), (AppPhase::Running, None));
}

/// However far the apps are, the server stops in time and leaves none.
#[tokio::test(start_paused = true)]
async fn a_server_that_stops_leaves_no_app() {
    for (behaviour, at_most) in [
        (Behaviour::default(), 0),
        (
            Behaviour {
                boot: 60 * SECOND,
                ..Behaviour::default()
            },
            0,
        ),
        (
            Behaviour {
                deaf: true,
                stop: 5 * SECOND,
                ..Behaviour::default()
            },
            5,
        ),
        (
            Behaviour {
                stop: 5 * SECOND,
                ..Behaviour::default()
            },
            // Its visitors have 3 seconds.
            8,
        ),
    ] {
        let s = server(4);
        s.behave(behaviour);
        let app = production(1);
        // One of them never ends by itself.
        let open = s.apps.open(&app, Instant::now() + SECOND).await;
        let hangs = at_most == 8;
        let open = open.ok().filter(|_| hangs);
        assert_eq!(s.host.machines.now(), 1);
        let stopped = Instant::now();
        let server = async {
            s.background.closed().await;
            Ok::<_, std::io::Error>(())
        };
        s.background.stop();
        let signals = Signals::new().unwrap();
        let served = s.background.serve(server, signals, 30 * SECOND);
        served.await.unwrap();
        assert_eq!(stopped.elapsed().as_secs(), at_most);
        assert_eq!(s.host.machines.now(), 0);
        // Nor does a late visitor start one.
        let late = s.open(&production(2)).await;
        assert_eq!(late.err(), Some(Unavailable::Starting));
        drop(open);
    }
}

/// Random visits to random apps, against the rules alone.
mod random {
    use std::collections::{HashMap, HashSet};

    use parking_lot::Mutex;
    use tokio::task::JoinSet;

    use super::*;

    const PLACES: [usize; 6] = [1, 2, 3, 4, 6, 8];
    const PREVIEWS: std::ops::Range<i64> = 100..140;
    /// The first number of the packages of tries.
    const TRIES: i64 = 1000;

    /// Splitmix64.
    struct Random(Mutex<u64>);

    impl Random {
        fn below(&self, end: u64) -> u64 {
            let mut state = self.0.lock();
            *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut bits = *state;
            bits = (bits ^ (bits >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            bits = (bits ^ (bits >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            (bits ^ (bits >> 31)) % end
        }

        /// Up to `most`.
        fn time(&self, most: Duration) -> Duration {
            Duration::from_millis(self.below(most.as_millis() as u64))
        }

        fn one_in(&self, count: u64) -> bool {
            self.below(count) == 0
        }

        fn app(&self) -> Deployed {
            // Half of the visits go to a few, which they also find in their pauses.
            let of = |all| if self.one_in(2) { 3 } else { all };
            if self.one_in(2) {
                return production(1 + self.below(of(11)) as i64);
            }
            let id = PREVIEWS.start + 5 * self.below(of(8)) as i64 + self.below(of(5)) as i64;
            deployed(id, 100 + (id % 5) as u8, true)
        }

        fn behaviour(&self) -> Behaviour {
            let some = |chance, most| match self.one_in(chance) {
                true => self.time(most),
                false => Duration::ZERO,
            };
            Behaviour {
                boot: self.time(2 * SECOND) + some(4, 20 * SECOND) + some(20, 100 * SECOND),
                broken: self.one_in(20),
                deaf: self.one_in(20),
                lasts: self.one_in(5).then(|| self.time(10 * MINUTE)),
                listens: some(4, 30 * SECOND),
                connects: some(10, 3 * SECOND),
                stop: some(2, 5 * SECOND),
                ..Behaviour::default()
            }
        }
    }

    /// Since when a deployment is offline, and until when it was.
    #[derive(Default)]
    struct Offline {
        since: HashMap<i64, Instant>,
        until: HashMap<i64, Instant>,
        /// When the database failed last.
        blind: Option<Instant>,
    }

    fn id_of(package: &str) -> i64 {
        package.trim_start_matches("/nix/store/").parse().unwrap()
    }

    /// Who runs now keeps to the rules.
    fn look(s: &Server, offline: &Mutex<Offline>, places: usize) {
        let ids: Vec<i64> = (s.host.machines.packages().iter())
            .map(|package| id_of(package))
            .collect();
        assert!(ids.len() <= places, "{ids:?} in {places} places");
        let previews: Vec<i64> = (ids.iter().copied())
            .filter(|id| PREVIEWS.contains(id))
            .collect();
        assert!(previews.len() <= (places / 2).max(1), "{previews:?}");
        for project in 0..5 {
            let of_project = previews.iter().filter(|id| *id % 5 == project).count();
            assert!(of_project <= 2, "{previews:?}");
        }
        let offline = offline.lock();
        for id in ids {
            if let Some(since) = offline.since.get(&id) {
                // Two looks at the database, ten seconds for requests, and five for the end.
                let since = offline.blind.map_or(*since, |blind| blind.max(*since));
                assert!(since.elapsed() <= 32 * SECOND, "{id} still runs");
            }
        }
    }

    async fn visitor(s: Arc<Server>, random: Arc<Random>, offline: Arc<Mutex<Offline>>) {
        let app = random.app();
        let asked = Instant::now();
        let deadline = asked
            + if random.one_in(3) {
                3 * SECOND
            } else {
                90 * SECOND
            };
        let stays = match random.one_in(5) {
            true => random.time(5 * SECOND),
            false => 200 * SECOND,
        };
        let opened = tokio::time::timeout(stays, s.apps.open(&app, deadline)).await;
        assert!(Instant::now() <= deadline.max(asked + stays) + SECOND);
        let Ok(Ok(mut connection)) = opened else {
            return;
        };
        let vm = {
            let vms = s.host.vms.lock();
            let mut own = vms.iter().rev().filter(|vm| vm.package == app.package);
            own.find(|vm| vm.is_there()).cloned()
        };
        for _ in 0..random.below(8) {
            sleep(random.time(20 * SECOND)).await;
            if connection.write_all(b"x").await.is_err() {
                // An app in use ends only by itself, if it is offline, or with the server.
                if s.background.is_closing() {
                    return;
                }
                let offline = offline.lock();
                let was_offline = offline.since.contains_key(&app.id)
                    || (offline.until.get(&app.id))
                        .is_some_and(|until| *until + 3 * SECOND >= asked);
                let failed = vm.is_none_or(|vm| vm.failed());
                assert!(was_offline || failed, "{} was stopped in use", app.id);
                return;
            }
        }
    }

    async fn round(seed: u64) -> usize {
        let random = Arc::new(Random(Mutex::new(seed)));
        let places = PLACES[(seed % 6) as usize];
        let s = Arc::new(server(places));
        let offline: Arc<Mutex<Offline>> = Arc::default();
        let mut tasks = JoinSet::new();
        let end = Instant::now() + 60 * MINUTE;
        let busy = random.time(10 * SECOND) + SECOND / 5;
        while Instant::now() < end {
            s.behave(random.behaviour());
            match random.below(100) {
                0..85 => {
                    let crowd = if random.one_in(20) { 20 } else { 1 };
                    for _ in 0..crowd {
                        tasks.spawn(visitor(s.clone(), random.clone(), offline.clone()));
                    }
                }
                85..90 => {
                    let (s, wait) = (s.clone(), random.time(4 * MINUTE));
                    let id = TRIES + random.below(1000) as i64;
                    tasks.spawn(async move {
                        let project = ProjectId::from_bytes(&[id as u8; 16]).unwrap();
                        let (app, package) = (app(), format!("/nix/store/{id}"));
                        let sent = std::path::Path::new("closure");
                        let started = Instant::now();
                        let version = trunk();
                        let tried = s.apps.try_out(project, &version, &app, &package, sent);
                        let _ = tokio::time::timeout(wait, tried).await;
                        assert!(started.elapsed() <= 126 * SECOND);
                    });
                }
                90..96 => {
                    let id = random.app().id;
                    let mut offline = offline.lock();
                    if offline.since.remove(&id).is_some() {
                        offline.until.insert(id, Instant::now());
                    } else {
                        offline.since.insert(id, Instant::now());
                    }
                    let ids: HashSet<i64> = offline.since.keys().copied().collect();
                    s.host.put_offline(&ids);
                }
                96 => *s.host.look.lock() = Some(random.time(2 * SECOND)),
                97 => {
                    let before = s.host.look.lock().take();
                    sleep(random.time(20 * SECOND)).await;
                    *s.host.look.lock() = before;
                    offline.lock().blind = Some(Instant::now());
                }
                _ => sleep(random.time(5 * MINUTE)).await,
            }
            let next = Instant::now() + random.time(busy);
            while Instant::now() < next {
                look(&s, &offline, places);
                sleep(random.time(SECOND) + SECOND / 1000).await;
            }
            while let Some(done) = tasks.try_join_next() {
                done.unwrap();
            }
        }
        assert!(s.host.machines.most_booting() <= 2);
        pauses(&s);

        // The server stops at this moment, whatever goes on.
        let stopped = Instant::now();
        s.background.stop();
        let served = s.background.serve(
            async {
                s.background.closed().await;
                Ok::<_, std::io::Error>(())
            },
            Signals::new().unwrap(),
            30 * SECOND,
        );
        served.await.unwrap();
        assert!(stopped.elapsed() <= 17 * SECOND);
        tasks.abort_all();
        while let Some(done) = tasks.join_next().await {
            assert!(done.is_ok() || done.is_err_and(|error| error.is_cancelled()));
        }
        assert_eq!(s.host.machines.now(), 0);
        s.host.begun.lock().len()
    }

    /// No app started before the pause of its last failure was over. Only failures that the program or the
    /// machine had by itself count here, so the real pause can be longer.
    fn pauses(s: &Server) {
        let mut failures: HashMap<String, Vec<Instant>> = HashMap::new();
        for (package, at) in s.host.failures.lock().iter() {
            failures.entry(package.clone()).or_default().push(*at);
        }
        for (package, at) in s.host.begun.lock().iter() {
            if id_of(package) >= TRIES {
                // A try waits for no pause.
                continue;
            }
            let before = failures.get(package).into_iter().flatten();
            let (mut last, mut count) = (None::<Instant>, 0);
            for failure in before.take_while(|failure| *failure < at) {
                if last.is_some_and(|last| *failure - last >= 10 * MINUTE) {
                    count = 0;
                }
                (last, count) = (Some(*failure), count + 1);
            }
            if let Some(last) = last {
                let pause = (SECOND * (1 << count.min(9))).min(5 * MINUTE);
                assert!(*at - last >= pause, "{package} paused for {:?}", *at - last);
            }
        }
    }

    #[test]
    fn random_visits_keep_to_the_rules() {
        let number = |name, default| {
            let value = std::env::var(name).ok();
            value.map_or(default, |value| value.parse().unwrap())
        };
        // `SHELTER_APP_ROUNDS=10000` for a real search.
        let (seed, rounds) = (
            number("SHELTER_APP_SEED", 0),
            number("SHELTER_APP_ROUNDS", 18),
        );
        let mut starts = 0;
        for seed in seed..seed + rounds {
            println!("seed {seed}");
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .start_paused(true)
                .build();
            starts += runtime.unwrap().block_on(round(seed));
        }
        assert!(starts > 100, "{starts}");
    }
}
