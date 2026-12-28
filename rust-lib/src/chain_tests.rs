use std::sync::{Arc, Mutex};

use super::*;
use crate::access::Access;

/// The library and the chain behind it, in as much as the hub sees of them.
#[derive(Default)]
struct Fake {
    /// Everyone's: what the chain has.
    of: Json,
    admins: Vec<Key>,
    rows: BTreeMap<String, Json>,
    keys: Vec<Json>,
    owed: bool,
    late: Option<Json>,
    refused: Option<String>,
    taken: bool,
    /// Every job, as it was asked for.
    asked: Vec<String>,
    /// The next job is kept waiting, refused with this, or done and undone.
    slow: bool,
    refuse: Option<String>,
    undo: bool,
    /// The next claim goes to someone else.
    lose: bool,
}

const SPACE: &str = "lab~0101010101010101~0909090909090909";
const CHANNEL: Key = [9; 32];
const ME: Key = [1; 32];
const BOB: Key = [2; 32];
const MY_CHAIN: Key = [101; 32];
const FIRST: Secret = [77; 32];

impl Fake {
    /// `following`: the caller's.
    fn call(&mut self, me: Key, following: &mut Option<Key>, q: &Json) -> Json {
        let op = q["op"].as_str().unwrap();
        match op {
            "me" => return json!({ "chain": hex::encode(me) }),
            "state" => {
                let Some(channel) = following else { return Json::Null };
                let admins: Vec<_> = self.admins.iter().map(hex::encode).collect();
                let rows: Vec<_> = self.rows.values().collect();
                let view = json!({ "of": self.of, "admins": admins, "rows": rows, "keys": self.keys, "owed": self.owed, "settled": !self.keys.is_empty() });
                return json!({ "channel": hex::encode(channel), "waiting": usize::from(self.late.is_some()), "problem": null,
                    "refused": self.refused, "taken": self.taken, "view": view });
            }
            "leave" => {
                *following = None;
                return json!({});
            }
            "follow" => {
                *following = key(&q["channel"]);
                return json!({});
            }
            _ => (),
        }
        self.asked.push(op.into());
        (self.refused, self.taken) = (None, false);
        if op == "claim" {
            *following = key(&q["channel"]);
        }
        if self.slow {
            self.late = Some(q.clone());
        } else if let Some(why) = self.refuse.take() {
            self.refused = Some(why);
        } else if !self.undo {
            self.carry_out(q);
        }
        json!({})
    }

    fn carry_out(&mut self, q: &Json) {
        let mut row = || drop(self.rows.insert(q["row"]["id"].as_str().unwrap().into(), q["row"].clone()));
        match q["op"].as_str().unwrap() {
            "claim" if std::mem::take(&mut self.lose) => (self.taken, self.refused) = (true, Some("taken".into())),
            "claim" => {
                row();
                (self.admins, self.of, self.keys) = (vec![MY_CHAIN], q["of"].clone(), vec![q["key"].clone()]);
            }
            "put" => row(),
            "remove" => {
                self.owed |= self.rows.remove(q["id"].as_str().unwrap()).is_some();
                self.next(&q["key"]);
            }
            "renew" => self.next(&q["key"]),
            "admins" => self.admins = q["admins"].as_array().unwrap().iter().map(|a| key(a).unwrap()).collect(),
            op => panic!("{op}"),
        }
    }

    fn next(&mut self, k: &Json) {
        if self.owed && k["epoch"] == self.keys.len() {
            self.keys.push(k.clone());
            self.owed = false;
        }
    }
}

/// A hub's side of one space.
struct Side {
    me: Key,
    chain: Arc<Mutex<Fake>>,
    link: Link,
    access: Access,
    tries: u8,
}

impl Side {
    fn on(chain: &Arc<Mutex<Fake>>, me: Key, access: Access) -> Self {
        let of = Arc::clone(chain);
        let following = Mutex::new(None);
        let call = move |q: &Json| Ok(of.lock().unwrap().call([100 + me[0]; 32], &mut following.lock().unwrap(), q));
        Side { me, chain: Arc::clone(chain), link: Link::new(Box::new(call)).unwrap(), access, tries: 0 }
    }

    fn new() -> Self {
        Self::on(&Arc::default(), ME, Access::found(CHANNEL, &ME, MY_CHAIN, "ann", FIRST))
    }

    /// One that has claimed a channel, with someone besides itself on the list.
    fn settled() -> Self {
        let mut s = Self::new();
        s.change(Change::Put(BOB, member("bob", Role::Editor, 2)));
        s.steps(5);
        assert_eq!(s.anchor().pending, []);
        s.chain.lock().unwrap().asked.clear();
        s
    }

    /// Another, who was invited to the same space.
    fn invited(&self, me: Key) -> Self {
        Self::on(&self.chain, me, Access::follow(CHANNEL, &me))
    }

    fn anchor(&self) -> &Anchor {
        self.access.anchor().unwrap()
    }

    fn change(&mut self, c: Change) {
        self.access = self.access.changed(&self.me, c).unwrap();
    }

    fn steps(&mut self, n: usize) {
        for _ in 0..n {
            let a = self.anchor().clone();
            let seen = self.link.step(SPACE, &a, &self.me, &mut self.tries).unwrap();
            self.access = self.access.saw(&a.channel, seen, &self.me);
        }
    }

    /// The key in force, as another hub would hand it over.
    fn hands(&self, to: &mut Side) -> bool {
        let (epoch, secret) = self.anchor().key().unwrap();
        let given = to.access.given(epoch, &secret, &to.me);
        let right = given.is_some();
        to.access = given.unwrap_or_else(|| to.access.clone());
        right
    }

    fn asked(&self) -> Vec<String> {
        std::mem::take(&mut self.chain.lock().unwrap().asked)
    }
}

fn member(name: &str, role: Role, who: u8) -> Member {
    Member { name: name.into(), role, chain: Some([100 + who; 32]) }
}

#[test]
fn a_list_goes_to_its_channel_and_is_in_force_meanwhile() {
    let mut s = Side::new();
    s.change(Change::Put(BOB, member("bob", Role::Admin, 2)));
    let all = s.access.members().cloned();
    assert_eq!(all.as_ref().unwrap().len(), 2);
    s.chain.lock().unwrap().slow = true;
    s.steps(3);
    assert_eq!((s.access.members(), s.anchor().claimed, s.anchor().settled), (all.as_ref(), false, false));
    assert_eq!(s.anchor().key(), Some((0, FIRST)), "its key is good from the start");
    assert_eq!(s.asked(), ["claim"], "asked for once");

    // It went through at last.
    {
        let mut c = s.chain.lock().unwrap();
        c.slow = false;
        let q = c.late.take().unwrap();
        c.carry_out(&q);
    }
    s.steps(4);
    assert_eq!((s.access.members(), s.anchor().claimed, s.anchor().settled), (all.as_ref(), true, true));
    assert_eq!((s.anchor().pending.len(), s.asked()), (0, vec!["put".into(), "admins".into()]));
    assert_eq!((&s.anchor().listed, s.anchor().key()), (&all.unwrap(), Some((0, FIRST))));
    s.steps(3);
    assert!(s.asked().is_empty(), "nothing more to ask");
}

#[test]
fn a_channel_someone_else_got_first_is_not_asked_for_again() {
    let mut s = Side::new();
    s.chain.lock().unwrap().lose = true;
    s.steps(5);
    assert_eq!((s.anchor().claimed, s.anchor().problem.as_deref()), (false, Some("taken")));
    assert_eq!(s.asked(), ["claim"]);
}

#[test]
fn an_admin_is_no_longer_one_before_their_row_goes() {
    let mut s = Side::settled();
    s.change(Change::Put(BOB, member("bob", Role::Admin, 2)));
    s.steps(2);
    assert_eq!((s.anchor().pending.len(), s.asked()), (0, vec!["admins".into()]));
    s.change(Change::Remove(BOB));
    assert_eq!(s.access.role(&BOB), None, "at once here");
    s.steps(4);
    assert_eq!(s.asked(), ["admins", "remove"]);
    assert_eq!(s.chain.lock().unwrap().admins, [MY_CHAIN]);
    assert_eq!((s.anchor().pending.len(), s.anchor().listed.len()), (0, 1));
}

#[test]
fn whoever_is_removed_lacks_the_key_that_comes_after() {
    let mut s = Side::settled();
    s.change(Change::Put([3; 32], member("cat", Role::Reader, 3)));
    s.steps(2);
    let (mut bob, mut cat) = (s.invited(BOB), s.invited([3; 32]));
    for other in [&mut bob, &mut cat] {
        other.steps(2);
        assert!(other.access.locked() && other.anchor().on_list, "on the list, and yet without the key");
        assert!(!other.access.may_edit() && other.anchor().cipher().is_none());
        assert!(other.access.given(0, &[5; 32], &other.me).is_none(), "not any key will do");
        assert!(s.hands(other));
        other.steps(1);
        assert_eq!(other.access.members(), s.access.members());
    }
    assert!(bob.access.may_edit() && !cat.access.may_edit(), "a reader only reads");
    assert!(!s.access.takes_from(Some(&cat.me)) && s.access.takes_from(Some(&BOB)));

    s.change(Change::Remove(BOB));
    s.steps(1);
    let next = s.anchor().next;
    assert!(next.is_some() && s.asked() == ["put"], "kept before anyone is told");
    s.steps(2);
    assert_eq!((s.anchor().key(), s.anchor().next), (next, None));
    for other in [&mut bob, &mut cat] {
        other.steps(1);
        assert!(other.access.locked());
    }
    assert!(!bob.anchor().on_list && !bob.access.may_edit() && bob.access.members().unwrap().is_empty());
    assert!(s.hands(&mut cat));
    cat.steps(1);
    assert_eq!(cat.access.members(), s.access.members());

    // Someone new reads what was written under the first key too.
    s.change(Change::Put([4; 32], member("dan", Role::Editor, 4)));
    s.steps(2);
    let mut dan = s.invited([4; 32]);
    dan.steps(2);
    assert!(s.hands(&mut dan));
    dan.steps(1);
    assert_eq!((dan.access.members(), &dan.anchor().keys), (s.access.members(), &s.anchor().keys));
    assert_eq!(dan.anchor().keys.len(), 2);
}

#[test]
fn a_removal_that_crossed_another_gets_a_key_of_its_own() {
    let mut s = Side::settled();
    s.chain.lock().unwrap().owed = true;
    s.steps(4);
    assert_eq!((s.asked(), s.anchor().keys.len()), (vec!["renew".into()], 2));
    // Not for those who are no admins to see to.
    s.chain.lock().unwrap().owed = true;
    let mut bob = s.invited(BOB);
    bob.steps(2);
    assert!(s.hands(&mut bob));
    bob.steps(3);
    assert!(s.asked().is_empty());
}

#[test]
fn a_list_made_for_another_space_is_refused() {
    let s = Side::settled();
    s.chain.lock().unwrap().of = "0202020202020202".into();
    let mut bob = s.invited(BOB);
    bob.steps(3);
    assert!(bob.anchor().problem.is_some() && bob.anchor().top.is_none() && bob.access.locked());
}

#[test]
fn a_refused_change_is_undone_here_and_said() {
    let mut s = Side::settled();
    s.chain.lock().unwrap().refuse = Some("no".into());
    s.change(Change::Put([3; 32], member("dan", Role::Editor, 3)));
    s.change(Change::Put([4; 32], member("fay", Role::Editor, 4)));
    s.steps(2);
    assert_eq!((s.access.role(&[3; 32]), s.anchor().refused.as_deref()), (None, Some("no")));
    s.steps(3);
    assert_eq!((s.access.role(&[4; 32]), s.anchor().pending.len()), (Some(Role::Editor), 0));
    assert_eq!(s.anchor().refused.as_deref(), Some("no"), "until the next change");
    s.change(Change::Remove([4; 32]));
    assert_eq!(s.anchor().refused, None);
}

#[test]
fn a_change_that_never_holds_is_given_up() {
    let mut s = Side::settled();
    s.chain.lock().unwrap().undo = true;
    s.change(Change::Remove(BOB));
    s.steps(25);
    assert_eq!(s.asked().len(), usize::from(TRIES));
    assert_eq!((s.access.role(&BOB), s.anchor().pending.len()), (Some(Role::Editor), 0));
    assert!(s.anchor().refused.is_some());
}

#[test]
fn it_is_all_kept() {
    let dir = std::env::temp_dir().join(format!("nool-chain-kept-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut s = Side::settled();
    s.change(Change::Put([3; 32], member("dan", Role::Admin, 3)));
    s.change(Change::Remove(BOB));
    s.steps(3);
    let new = Side::new().access;
    for a in [s.access, new] {
        a.save(&dir, "lab").unwrap();
        assert_eq!(Access::load(&dir, "lab", &ME).unwrap(), a);
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn half_a_key_will_not_do_on_the_chain() {
    let bob = Member { chain: None, ..member("bob", Role::Editor, 2) };
    let s = Side::settled();
    assert!(s.access.changed(&ME, Change::Put([3; 32], bob.clone())).is_err());
    // One that is on the list already keeps the other half.
    let renamed = s.access.changed(&ME, Change::Put(BOB, Member { name: "rob".into(), ..bob })).unwrap();
    assert_eq!(renamed.members().unwrap()[&BOB], member("rob", Role::Editor, 2));
}
