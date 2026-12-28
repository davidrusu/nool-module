//! Against a local chain: NODE=http://127.0.0.1:18080 FUNDS=<wallet key>,… cargo test -- --ignored

use std::time::{Duration, Instant};

use nool_chain::{Config, Epoch, Error, Link, Row, Space, View, chain_key};

fn config(who: u8, dir: &std::path::Path) -> Config {
    let mut funds = [0; 32];
    // Of several, each their own: two who pay with one coin wait for one another.
    let all = std::env::var("FUNDS").expect("FUNDS");
    let all: Vec<&str> = all.split(',').collect();
    hex::decode_to_slice(all[who as usize % all.len()], &mut funds).unwrap();
    let seed = [who; 32];
    let node = std::env::var("NODE").expect("NODE");
    Config {
        node: Link::Http(node.parse().unwrap()),
        dir: dir.join(who.to_string()),
        seed,
        funds: Some(funds),
        turn: 10,
    }
}

fn row(who: u8) -> Row {
    Row { id: [who; 32], epoch: 0, sealed: vec![who; 40] }
}

fn key(epoch: u32, k: u8) -> Epoch {
    Epoch { epoch, hash: [k; 32], before: vec![k; 72] }
}

/// Again while what is wrong is passing, as the service does: runs beside this one share its wallet.
async fn again<T>(f: impl AsyncFn() -> Result<T, Error>) -> T {
    let t = Instant::now();
    loop {
        match f().await {
            Ok(v) => return v,
            Err(e) if e.passing() && t.elapsed() < Duration::from_secs(60) => {
                println!("again: {e}");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            Err(e) => panic!("{e}"),
        }
    }
}

async fn until(what: &str, space: &Space, want: impl Fn(&View) -> bool) -> View {
    let t = Instant::now();
    loop {
        let v = space.view().await.unwrap();
        if want(&v) {
            println!("{:>6.1} s  {what}", t.elapsed().as_secs_f64());
            return v;
        }
        assert!(t.elapsed() < Duration::from_secs(90), "{what}: still {v:?}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a local chain"]
async fn admins_keep_the_list_and_others_follow_it() {
    let dir = tempfile::tempdir().unwrap();
    let [ann, bob, eve] = [1, 2, 3].map(|w| config(w, dir.path()));
    let t = Instant::now();
    let channel = again(async || ann.claim().await).await;
    println!("{:>6.1} s  claimed", t.elapsed().as_secs_f64());
    assert_eq!(ann.admins(channel).await.unwrap(), Some(vec![chain_key(&ann.seed)]));

    // Someone else cannot take it over.
    assert!(eve.configure(channel, &[chain_key(&eve.seed)]).await.is_err());

    let a = Space::open(ann.clone(), channel).await.unwrap();
    a.found(b"lab", &key(0, 1), &row(1)).await.unwrap();
    a.put(&row(2)).await.unwrap();
    let e = Space::open(eve.clone(), channel).await.unwrap();
    let v = until("a reader sees both", &e, |v| v.members.len() == 2).await;
    assert_eq!((&v.members[..], &v.keys[..], &v.space[..]), (&[row(1), row(2)][..], &[key(0, 1)][..], &b"lab"[..]));
    until("and that it is final", &e, |v| v.settled).await;
    assert!(matches!(e.put(&row(3)).await, Err(Error::NotAdmin)));

    // Another admin; both write at once and neither's is lost.
    again(async || a.set_admins(&[chain_key(&ann.seed), chain_key(&bob.seed)]).await).await;
    let b = Space::open(bob.clone(), channel).await.unwrap();
    let (four, five) = (row(4), row(5));
    let (x, y) = tokio::join!(a.put(&four), b.put(&five));
    x.unwrap();
    y.unwrap();
    until("two admins' writes at once both arrive", &e, |v| v.members.len() == 4).await;

    // Both remove someone at once, each with a next key: one of the keys is it, and as it may have
    // been given to whom the other removed, another is owed.
    let (ka, kb) = (key(1, 11), key(1, 12));
    let (x, y) = tokio::join!(a.remove(&[4; 32], &ka), b.remove(&[5; 32], &kb));
    x.unwrap();
    y.unwrap();
    let v = until("both are gone", &e, |v| v.members.len() == 2 && v.keys.len() == 2).await;
    println!("         owed: {}, by {}", v.owed, if v.keys[1] == ka { "ann's" } else { "bob's" });
    if v.owed {
        b.renew(&key(2, 13)).await.unwrap();
        until("the next key", &e, |v| v.keys.len() == 3 && !v.owed).await;
    }

    // Taken off the admins, what one still writes reaches nobody.
    again(async || a.set_admins(&[chain_key(&ann.seed)]).await).await;
    let _ = b.put(&row(6)).await;
    a.put(&row(7)).await.unwrap();
    let v = until("a removed admin's write stays out", &e, |v| v.members.iter().any(|m| m.id == [7; 32])).await;
    assert!(v.members.iter().all(|m| m.id != [6; 32]));
    assert_eq!(v.admins, [chain_key(&ann.seed)]);
}
