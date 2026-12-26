//! Who is a member, by what a root key signs.

mod common;

use avcs_core::identity::{Keypair, PublicKey};
use avcs_objects::RoleName;
use avcs_repo::{Signer, WriteError, Writer};
use avcs_store::ObjectStore;
use avcs_store::membership::{Admins, memberships};
use common::{Repo, keypair};

fn public(key: &Keypair) -> PublicKey {
    PublicKey::from_pem(&key.public_key).unwrap()
}

fn by<'s>(store: &'s ObjectStore, key: &Keypair) -> Writer<'s> {
    Writer::new(store).signed_by(Signer {
        key_id: "root".into(),
        private_key: key.private_key.clone(),
    })
}

#[test]
fn a_root_key_appoints_and_revokes() {
    let repo = Repo::new();
    let (key, second) = (keypair(), keypair());
    let role = |store: &ObjectStore, key: &Keypair| {
        let sig = avcs_core::identity::sign_message(&key.private_key, "m").unwrap();
        Admins::load(store).unwrap().role_of("a", "m", &sig)
    };
    let mut to = by(&repo.store, &repo.root);
    let one = to.appoint("a", &public(&key), RoleName::Admin).unwrap();
    to.flush().unwrap();
    assert_eq!(repo.store.get_ref("member:a").unwrap(), Some(one));
    assert_eq!(role(&repo.store, &key), Some(RoleName::Admin));
    let two = to
        .appoint("a", &public(&second), RoleName::Reviewer)
        .unwrap();
    // The same key under another name goes, too.
    let _ = to.appoint("b", &public(&key), RoleName::Proposer).unwrap();
    to.flush().unwrap();

    let made = to.revoke(&public(&key)).unwrap();
    to.flush().unwrap();
    assert_eq!(made.len(), 2);
    assert_eq!(role(&repo.store, &key), None);
    assert_eq!(role(&repo.store, &second), Some(RoleName::Reviewer));
    // Who has another key is still a member; who has not, is not.
    assert_eq!(repo.store.get_ref("member:a").unwrap(), Some(two));
    assert_eq!(
        repo.store.get_ref("member:b").unwrap(),
        Some(made[1].clone())
    );

    // It does not come back.
    let again = to.appoint("a", &public(&key), RoleName::Reader);
    assert!(matches!(again, Err(WriteError::Repo(_))));
    assert_eq!(
        to.revoke(&public(&keypair())).unwrap(),
        Vec::<String>::new()
    );
}

#[test]
fn nobody_else_says_who_is_a_member() {
    let repo = Repo::new();
    let admin = repo.member("a", "admin");
    let new = public(&keypair());
    let before = repo.store.list_oids(None).unwrap();
    for key in [&admin, &keypair()] {
        let mut to = by(&repo.store, key);
        assert!(to.appoint("b", &new, RoleName::Reader).is_err());
        assert!(to.revoke(&public(&admin)).is_err());
        assert!(to.endorse(&before[0]).is_err());
        to.flush().unwrap();
    }
    assert!(
        Writer::new(&repo.store)
            .appoint("b", &new, RoleName::Reader)
            .is_err()
    );
    // Without the root key on this device its signature would not count here.
    let unrooted = repo.unrooted();
    assert!(
        by(&unrooted, &repo.root)
            .appoint("b", &new, RoleName::Reader)
            .is_err()
    );

    let mut to = by(&repo.store, &repo.root);
    let long = "a".repeat(129);
    let wide = "%".repeat(43);
    for name in ["", "a/b", "a\\b", "a\nb", &long, &wide] {
        assert!(
            to.appoint(name, &new, RoleName::Reader).is_err(),
            "{name:?}"
        );
    }
    assert!(
        to.appoint("b", &new, RoleName::Other("king".into()))
            .is_err()
    );
    to.flush().unwrap();
    assert_eq!(repo.store.list_oids(None).unwrap(), before);
    for name in [&long[1..], &wide[1..]] {
        let _ = to.appoint(name, &new, RoleName::Reader).unwrap();
        to.flush().unwrap();
    }
}

#[test]
fn a_new_root_key_signs_a_revocation_again() {
    let repo = Repo::new();
    let key = repo.member("a", "admin");
    repo.revoke("a", "admin", &key);
    let all = memberships(&repo.store).unwrap();
    let gone = all.iter().find(|m| m.revokes).unwrap();
    assert_eq!(gone.root, Some(public(&repo.root)));

    let new = keypair();
    let both = repo
        .unrooted()
        .with_roots([public(&new), public(&repo.root)]);
    let mut to = by(&both, &new);
    to.endorse(&gone.oid).unwrap();
    to.flush().unwrap();
    let only_new = repo.unrooted().with_roots([public(&new)]);
    let after = memberships(&only_new).unwrap();
    assert_eq!(after.len(), 2);
    for m in after {
        assert_eq!(m.root, m.revokes.then(|| public(&new)));
    }
    // It is the same record, only signed by another.
    assert_eq!(
        both.get(&gone.oid).unwrap().str_field("createdAt"),
        Some("t")
    );
    assert!(to.endorse(&repo.intent()).is_err());
}
