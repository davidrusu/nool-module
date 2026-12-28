use super::*;
use crate::access::{Change, Identity, Member, Members, opened};

const NOW: u64 = 1_800_000_000_000;
const EVE: Key = [3; 32];

fn member(role: Role) -> Member {
    Member { name: "x".into(), role, chain: None }
}

fn list(me: &Key) -> Access {
    Access::new(Some(Members::from([(*me, member(Role::Admin))])), me)
}

fn reader() -> Access {
    Access::new(list(&[9; 32]).members().cloned(), &[1; 32])
}

fn request(name: &str, asked_ms: u64) -> Request {
    Request { name: name.into(), chain: [7; 32], asked_ms, key: false, card: vec![4; CARD] }
}

fn frame(name: &str, asked_ms: u64) -> Vec<u8> {
    encode(&request(name, asked_ms))
}

fn for_key(card: u8) -> Vec<u8> {
    encode(&Request { key: true, card: vec![card; CARD], ..request("eve", NOW) })
}

fn hear(r: &mut Requests, access: &Access, me: &Key, from: Key, frame: &[u8], now_ms: u64) -> bool {
    r.hear(access, me, from, frame, Instant::now(), now_ms)
}

#[test]
fn a_request_reaches_an_admin_with_the_askers_key() {
    let (ann, bob) = (Identity::fresh().unwrap(), Identity::fresh().unwrap());
    let mut asks = Requests::default();
    asks.ask(request("  bob\n the  builder ", NOW));
    let sealed = bob.seal("lab", &asks.due(Instant::now(), NOW).unwrap()).unwrap();
    assert!(is_one(&sealed) && !is_one(&sealed[SEAL..]) && !is_one(&bob.seal("lab", b"x").unwrap()));

    let access = list(&ann.key);
    // To everything else it is a stranger's frame, and of no kind that edits.
    assert_eq!(access.unseal("lab", &sealed), Some((&sealed[SEAL..], None)));
    assert!(opened("lap", &sealed).is_none(), "another space's");
    let (frame, from) = opened("lab", &sealed).unwrap();
    assert_eq!(from, bob.key);
    let mut held = Requests::default();
    assert!(hear(&mut held, &access, &ann.key, from, frame, NOW));
    assert_eq!(held.waiting(), [(&bob.key, &request("bob the builder", NOW))]);
    assert!(!hear(&mut held, &access, &ann.key, from, frame, NOW), "said again");

    // On the list, it is answered; and removed later, it does not come back by itself.
    let with_bob = access.changed(&ann.key, Change::Put(bob.key, member(Role::Editor))).unwrap();
    assert!(held.settle(&with_bob, &ann.key, Instant::now()) && held.count() == 0);
    assert!(!hear(&mut held, &access, &ann.key, from, frame, NOW));
}

#[test]
fn what_is_turned_down_stays_down_until_asked_anew() {
    let me = [1; 32];
    let (access, mut r) = (list(&me), Requests::default());
    assert!(hear(&mut r, &access, &me, EVE, &frame("eve", NOW - 5), NOW));
    assert!(r.dismiss(&EVE) && !r.dismiss(&EVE));
    assert!(!hear(&mut r, &access, &me, EVE, &frame("eve", NOW - 5), NOW));
    assert!(hear(&mut r, &access, &me, EVE, &frame("eve again", NOW), NOW));
    assert_eq!(r.waiting()[0].1.name, "eve again");
}

#[test]
fn only_admins_take_note_and_of_sound_requests_alone() {
    let me = [1; 32];
    let mut r = Requests::default();
    assert!(!hear(&mut r, &reader(), &me, EVE, &frame("eve", NOW), NOW), "not an admin");
    let access = list(&me);
    assert!(!hear(&mut r, &access, &me, me, &frame("me", NOW), NOW), "on the list");
    let good = frame("eve", NOW);
    assert!(!hear(&mut r, &access, &me, EVE, &good, NOW + FOR_MS + 1), "too old");
    // From delivery's history, days after it was sent.
    assert!(hear(&mut Requests::default(), &access, &me, EVE, &good, NOW + FOR_MS - 1));
    for bad in [&good[..HEAD - 1], &[&good[..HEAD], &[0xff]].concat(), &frame(&"n".repeat(NAME_MAX + 1), NOW)] {
        assert!(!hear(&mut r, &access, &me, EVE, bad, NOW));
    }
    for n in 0..MAX_HELD + 5 {
        let mut key = [0; 32];
        key[..8].copy_from_slice(&(n as u64 + 500).to_le_bytes());
        hear(&mut r, &access, &me, key, &good, NOW);
    }
    assert_eq!(r.count(), MAX_HELD);
    assert!(r.settle(&reader(), &me, Instant::now()) && r.count() == 0, "no longer an admin");
}

#[test]
fn it_is_said_once_and_again_when_someone_comes() {
    let (mut r, me, t) = (Requests::default(), [1; 32], Instant::now());
    let s = Duration::from_secs;
    assert!(r.due(t, NOW).is_none());
    r.ask(request("ann", NOW));
    assert!(r.due(t, NOW).is_some() && r.due(t + s(9000), NOW).is_none());
    r.someone_came();
    assert!(r.due(t + s(119), NOW).is_none() && r.due(t + s(120), NOW).is_some());
    assert!(r.due(t + s(9000), NOW).is_none());
    r.someone_came();
    assert!(r.due(t + s(9000), NOW + FOR_MS + 1).is_none(), "given up");
    assert!(!r.settle(&reader(), &me, t) && r.asked_ms() == Some(NOW));
    assert!(r.settle(&list(&me), &me, t) && r.asked_ms().is_none());
}

#[test]
fn one_for_the_key_is_said_again_ever_more_rarely() {
    let (mut r, mut t) = (Requests::default(), Instant::now());
    r.ask(Request { key: true, ..request("ann", NOW) });
    let mut gaps = Vec::new();
    let mut last = t;
    for _ in 0..7200 {
        if r.due(t, NOW).is_some() {
            gaps.push((t - last).as_secs());
            last = t;
        }
        t += Duration::from_secs(1);
    }
    assert_eq!(gaps, [0, 20, 40, 80, 160, 320, 640, 1280, 1800, 1800]);
}

#[test]
fn whoever_is_on_the_list_is_given_the_key_once() {
    let (me, t) = ([1; 32], Instant::now());
    let mut r = Requests::default();
    // Not on it: for the admin to say. Then it is, and the key goes out at once.
    assert!(hear(&mut r, &list(&me), &me, EVE, &for_key(4), NOW));
    assert!(r.parcels(&list(&me), t + ANSWER).is_empty());
    let access = list(&me).changed(&me, Change::Put(EVE, member(Role::Reader))).unwrap();
    assert!(r.settle(&access, &me, t) && r.count() == 0);
    assert_eq!(r.parcels(&access, t), [(EVE, vec![4; CARD])]);
    assert!(r.parcels(&access, t + ANSWER).is_empty());

    // Asked again, any member answers, unless another was faster.
    let mut bob = Requests::default();
    for (r, me) in [(&mut r, [1; 32]), (&mut bob, [2; 32])] {
        assert!(hear(r, &access, &me, EVE, &for_key(5), NOW), "a new card is kept");
        assert!(!hear(r, &access, &me, EVE, &for_key(5), NOW));
    }
    let late = Instant::now() + ANSWER;
    r.given(&EVE);
    assert!(r.parcels(&access, late).is_empty());
    assert_eq!(bob.parcels(&access, late), [(EVE, vec![5; CARD])]);

    // A new key goes to all who are still on the list.
    r.hand_out(late);
    assert_eq!(r.parcels(&access, late).len(), 1);
    r.hand_out(late);
    assert!(r.parcels(&list(&me), late).is_empty());
    assert!(r.settle(&list(&me), &me, late) && r.cards.is_empty());
}

#[test]
fn a_reader_may_ask_to_edit() {
    let me = [1; 32];
    let access = list(&me).changed(&me, Change::Put(EVE, member(Role::Reader))).unwrap();
    let mut r = Requests::default();
    assert!(hear(&mut r, &access, &me, EVE, &frame("eve", NOW), NOW) && r.count() == 1);
    let access = access.changed(&me, Change::Put(EVE, member(Role::Editor))).unwrap();
    assert!(r.settle(&access, &me, Instant::now()) && r.count() == 0);
}

#[test]
fn a_parcel_is_read_as_it_was_written() {
    let f = parcel_frame(7, &EVE, &[8; PARCEL]);
    assert_eq!(parcel_in(&f), Some((7, EVE, &[8; PARCEL][..])));
    assert!(parcel_in(&f[1..]).is_none() && parcel_in(&for_key(4)).is_none());
}

#[test]
fn requests_are_kept() {
    let dir = std::env::temp_dir().join(format!("nool-requests-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (me, t) = ([1; 32], Instant::now());
    let access = list(&me).changed(&me, Change::Put([6; 32], member(Role::Reader))).unwrap();
    let mut r = Requests::default();
    r.ask(Request { key: true, ..request("ann", NOW) });
    hear(&mut r, &access, &me, EVE, &frame("é\"", NOW - 1), NOW);
    hear(&mut r, &access, &me, [4; 32], &frame("gone", NOW - 1), NOW);
    hear(&mut r, &access, &me, [6; 32], &for_key(1), NOW);
    r.dismiss(&[4; 32]);
    r.save(&dir, "lab").unwrap();
    let mut back = Requests::load(&dir, "lab");
    assert_eq!((back.waiting(), back.asked_ms(), &back.cards), (r.waiting(), Some(NOW), &r.cards));
    assert!(!hear(&mut back, &access, &me, [4; 32], &frame("gone", NOW - 1), NOW));
    assert_eq!(back.due(t, NOW), r.due(t, NOW));
    std::fs::write(path(&dir, "lab"), "{").unwrap();
    assert_eq!(Requests::load(&dir, "lab").count(), 0);
    std::fs::remove_dir_all(&dir).unwrap();
}
