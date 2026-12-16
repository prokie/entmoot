use std::collections::HashSet;
use std::path::Path;

use entmoot_proto::wire::{AuthErrorCode, ChannelKind, Role};
use tempfile::tempdir;

use super::*;

#[tokio::test]
async fn defaults_and_single_use_invite_redemption() {
    let dir = tempdir().unwrap();
    let db = Database::open(&dir.path().join("entmoot.db"))
        .await
        .unwrap();

    let bootstrap = db.ensure_defaults().await.unwrap().expect("owner invite");
    assert_eq!(bootstrap.role, Role::Owner);
    assert_eq!(bootstrap.max_uses, 1);

    let channels = db.list_channels().await.unwrap();
    assert_eq!(channels.len(), 2);
    assert_eq!(channels[0].name, "general");
    assert_eq!(channels[1].name, "Lounge");

    // First user claims bootstrap owner invite.
    let owner = db
        .register_user_with_invite(&[1u8; 32], "Pontus", &bootstrap.code)
        .await
        .unwrap()
        .expect("owner registration");
    assert_eq!(owner.role, Role::Owner);
    assert_eq!(owner.display_name, "Pontus");

    // Second user attempting to reuse the single-use invite must fail as exhausted.
    let err = db
        .register_user_with_invite(&[2u8; 32], "Intruder", &bootstrap.code)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(err, AuthErrorCode::AuthErrorInviteExhausted);

    // Unknown invite code must fail as invalid.
    let err = db
        .register_user_with_invite(&[3u8; 32], "Bob", "does-not-exist")
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(err, AuthErrorCode::AuthErrorInvalidInvite);

    // Once users exist, ensure_defaults does not mint another owner invite.
    assert!(db.ensure_defaults().await.unwrap().is_none());
}

#[tokio::test]
async fn members_leave_keeping_their_messages_and_rejoin_with_an_invite() {
    let dir = tempdir().unwrap();
    let db = Database::open(&dir.path().join("entmoot.db"))
        .await
        .unwrap();
    let bootstrap = db.ensure_defaults().await.unwrap().unwrap();
    let owner = db
        .register_user_with_invite(&[1u8; 32], "Owner", &bootstrap.code)
        .await
        .unwrap()
        .unwrap();
    let invite = db.create_invite(Role::Admin, None, 0, 0).await.unwrap();
    let bob = db
        .register_user_with_invite(&[2u8; 32], "Bob", &invite.code)
        .await
        .unwrap()
        .unwrap();
    let general = db.list_channels().await.unwrap().remove(0);
    let msg = db
        .create_message(&general.id, &bob.id, "bye", None, &[])
        .await
        .unwrap();
    db.mark_read(&bob.id, &general.id, &msg.id).await.unwrap();

    // The last owner cannot leave.
    assert!(matches!(
        db.leave_server(&owner.id).await,
        Err(MemberError::LastOwner)
    ));

    db.leave_server(&bob.id).await.unwrap();
    db.leave_server(&bob.id).await.unwrap();
    let members: Vec<String> = db
        .list_users()
        .await
        .unwrap()
        .into_iter()
        .map(|u| u.id)
        .collect();
    assert_eq!(members, std::slice::from_ref(&owner.id));
    assert!(db.find_user_by_pubkey(&[2u8; 32]).await.unwrap().is_none());
    assert!(db.list_read_states(&bob.id).await.unwrap().is_empty());
    let messages = db
        .list_messages(&general.id, HistoryPage::Newest, 10)
        .await
        .unwrap()
        .messages;
    assert_eq!(messages[0].author_name, "Bob");

    // Coming back takes an invite and gives back the same user, in the invite's role.
    let invite = db.create_invite(Role::Member, None, 1, 0).await.unwrap();
    let back = db
        .register_user_with_invite(&[2u8; 32], "Robert", &invite.code)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(back.id, bob.id);
    assert_eq!(back.created_at_ms, bob.created_at_ms);
    let found = db.find_user_by_pubkey(&[2u8; 32]).await.unwrap().unwrap();
    assert_eq!(
        (found.id, found.display_name.as_str(), found.role),
        (bob.id.clone(), "Robert", Role::Member)
    );

    // A member registering again changes nothing and leaves the invite unused.
    let invite = db.create_invite(Role::Owner, None, 1, 0).await.unwrap();
    assert_eq!(
        db.register_user_with_invite(&[2u8; 32], "Bob", &invite.code)
            .await
            .unwrap()
            .unwrap_err(),
        AuthErrorCode::AuthErrorInternal
    );
    let found = db.find_user_by_pubkey(&[2u8; 32]).await.unwrap().unwrap();
    assert_eq!(found.role, Role::Member);

    // With a second owner, the first may leave; then the second is the last one.
    let co_owner = db
        .register_user_with_invite(&[3u8; 32], "Co", &invite.code)
        .await
        .unwrap()
        .unwrap();
    db.leave_server(&owner.id).await.unwrap();
    assert!(matches!(
        db.leave_server(&co_owner.id).await,
        Err(MemberError::LastOwner)
    ));
}

/// A database with its first owner, who joined with the bootstrap invite and key `[1; 32]`.
async fn db_with_owner(dir: &Path) -> (Database, UserRow) {
    let db = Database::open(&dir.join("entmoot.db")).await.unwrap();
    let bootstrap = db.ensure_defaults().await.unwrap().unwrap();
    let owner = db
        .register_user_with_invite(&[1u8; 32], "Owner", &bootstrap.code)
        .await
        .unwrap()
        .unwrap();
    (db, owner)
}

#[tokio::test]
async fn removed_members_rejoin_with_an_invite_unless_banned() {
    let dir = tempdir().unwrap();
    let (db, owner) = db_with_owner(dir.path()).await;
    let invite = db.create_invite(Role::Member, None, 0, 0).await.unwrap();
    let bob = db
        .register_user_with_invite(&[2u8; 32], "Bob", &invite.code)
        .await
        .unwrap()
        .unwrap();

    // Removed without a ban, Bob is no member until an invite brings him back.
    db.remove_member(&bob.id, &owner.id, false).await.unwrap();
    assert!(db.find_user_by_id(&bob.id).await.unwrap().is_none());
    assert!(matches!(
        db.remove_member(&bob.id, &owner.id, false).await,
        Err(MemberError::NotMember)
    ));
    assert!(db.list_bans().await.unwrap().is_empty());
    db.register_user_with_invite(&[2u8; 32], "Bob", &invite.code)
        .await
        .unwrap()
        .unwrap();

    // Banned, no invite brings him back, and trying does not use the invite up.
    db.remove_member(&bob.id, &owner.id, true).await.unwrap();
    let single_use = db.create_invite(Role::Member, None, 1, 0).await.unwrap();
    assert_eq!(
        db.register_user_with_invite(&[2u8; 32], "Bob", &single_use.code)
            .await
            .unwrap()
            .unwrap_err(),
        AuthErrorCode::AuthErrorBanned
    );
    assert_eq!(
        db.find_invite(&single_use.code)
            .await
            .unwrap()
            .unwrap()
            .uses,
        0
    );
    let bans = db.list_bans().await.unwrap();
    assert_eq!(bans.len(), 1);
    assert_eq!(
        (
            bans[0].user_id.as_str(),
            bans[0].display_name.as_str(),
            bans[0].public_key.as_slice(),
            bans[0].banned_by.as_deref(),
        ),
        (
            bob.id.as_str(),
            "Bob",
            &[2u8; 32][..],
            Some(owner.id.as_str())
        )
    );

    // Unbanned, he still needs an invite, and the same one now works.
    assert!(db.unban(&bob.id).await.unwrap());
    assert!(!db.unban(&bob.id).await.unwrap());
    assert!(db.find_user_by_pubkey(&[2u8; 32]).await.unwrap().is_none());
    let back = db
        .register_user_with_invite(&[2u8; 32], "Bob", &single_use.code)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(back.id, bob.id);

    // The last owner cannot be removed, even by another member's request.
    assert!(matches!(
        db.remove_member(&owner.id, &bob.id, true).await,
        Err(MemberError::LastOwner)
    ));
    assert!(db.list_bans().await.unwrap().is_empty());
}

#[tokio::test]
async fn roles_change_but_the_server_keeps_an_owner() {
    let dir = tempdir().unwrap();
    let (db, owner) = db_with_owner(dir.path()).await;
    let invite = db.create_invite(Role::Owner, None, 0, 0).await.unwrap();
    let co = db
        .register_user_with_invite(&[2u8; 32], "Co", &invite.code)
        .await
        .unwrap()
        .unwrap();

    let demoted = db.set_member_role(&co.id, Role::Admin).await.unwrap();
    assert_eq!(
        (demoted.id.as_str(), demoted.role),
        (co.id.as_str(), Role::Admin)
    );
    assert_eq!(
        db.find_user_by_id(&co.id).await.unwrap().unwrap().role,
        Role::Admin
    );

    // The only owner keeps the role; once there is another, they may give it up.
    assert!(matches!(
        db.set_member_role(&owner.id, Role::Member).await,
        Err(MemberError::LastOwner)
    ));
    db.set_member_role(&co.id, Role::Owner).await.unwrap();
    db.set_member_role(&owner.id, Role::Member).await.unwrap();
    assert!(matches!(
        db.set_member_role(&co.id, Role::Admin).await,
        Err(MemberError::LastOwner)
    ));
    // Making the last owner an owner again changes nothing and is allowed.
    db.set_member_role(&co.id, Role::Owner).await.unwrap();

    db.leave_server(&owner.id).await.unwrap();
    assert!(matches!(
        db.set_member_role(&owner.id, Role::Admin).await,
        Err(MemberError::NotMember)
    ));
}

#[tokio::test]
async fn usable_invites_are_listed_up_to_a_role_and_revoked_ones_stop_working() {
    let dir = tempdir().unwrap();
    let (db, owner) = db_with_owner(dir.path()).await;
    let member = db
        .create_invite(Role::Member, Some(&owner.id), 0, 3600)
        .await
        .unwrap();
    let admin = db.create_invite(Role::Admin, None, 2, 0).await.unwrap();
    let owners = db.create_invite(Role::Owner, None, 1, 0).await.unwrap();
    let used_up = db.create_invite(Role::Member, None, 1, 0).await.unwrap();
    db.register_user_with_invite(&[2u8; 32], "Bob", &used_up.code)
        .await
        .unwrap()
        .unwrap();
    let expired = db.create_invite(Role::Member, None, 0, 0).await.unwrap();
    sqlx::query("UPDATE invites SET expires_at_ms = 1 WHERE code = ?1")
        .bind(&expired.code)
        .execute(&db.pool)
        .await
        .unwrap();

    let codes = |invites: Vec<InviteRow>| -> HashSet<String> {
        invites.into_iter().map(|i| i.code).collect()
    };
    assert_eq!(
        codes(db.list_invites(Role::Admin).await.unwrap()),
        HashSet::from([member.code.clone(), admin.code.clone()])
    );
    assert_eq!(
        codes(db.list_invites(Role::Owner).await.unwrap()),
        HashSet::from([member.code.clone(), admin.code.clone(), owners.code.clone()])
    );
    let listed = db.find_invite(&member.code).await.unwrap().unwrap();
    assert_eq!(listed.created_by.as_deref(), Some(owner.id.as_str()));
    assert!(listed.expires_at_ms.is_some());

    assert!(db.delete_invite(&member.code).await.unwrap());
    assert!(!db.delete_invite(&member.code).await.unwrap());
    assert_eq!(
        db.register_user_with_invite(&[3u8; 32], "Carol", &member.code)
            .await
            .unwrap()
            .unwrap_err(),
        AuthErrorCode::AuthErrorInvalidInvite
    );
}

fn names(channels: &[ChannelRow], kind: ChannelKind) -> Vec<&str> {
    channels
        .iter()
        .filter(|c| c.kind == kind)
        .map(|c| c.name.as_str())
        .collect()
}

#[tokio::test]
async fn channels_are_renamed_moved_and_deleted_with_their_messages() {
    let dir = tempdir().unwrap();
    let db = Database::open(&dir.path().join("entmoot.db"))
        .await
        .unwrap();
    let invite = db.ensure_defaults().await.unwrap().unwrap();
    let owner = db
        .register_user_with_invite(&[1u8; 32], "Owner", &invite.code)
        .await
        .unwrap()
        .unwrap();
    let general = db.list_channels().await.unwrap().remove(0);
    let a = db
        .create_channel("a", ChannelKind::ChannelText, 0)
        .await
        .unwrap();
    let b = db
        .create_channel("b", ChannelKind::ChannelText, 0)
        .await
        .unwrap();

    // Rename and move `b` to the top; the voice channel stays where it is.
    let moved = db
        .update_channel(
            &b.id,
            &ChannelChanges {
                name: Some("bee".into()),
                position: Some(0),
                ..ChannelChanges::default()
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!((moved.name.as_str(), moved.position), ("bee", 0));
    let channels = db.list_channels().await.unwrap();
    assert_eq!(
        names(&channels, ChannelKind::ChannelText),
        ["bee", "general", "a"]
    );
    assert_eq!(names(&channels, ChannelKind::ChannelVoice), ["Lounge"]);

    // A position past the end moves the channel last.
    let moved = db
        .update_channel(
            &b.id,
            &ChannelChanges {
                position: Some(99),
                ..ChannelChanges::default()
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(moved.position, 2);
    let channels = db.list_channels().await.unwrap();
    assert_eq!(
        names(&channels, ChannelKind::ChannelText),
        ["general", "a", "bee"]
    );

    // A server has one AFK channel: picking another takes the role from the first.
    let lounge = channels
        .iter()
        .find(|c| c.kind == ChannelKind::ChannelVoice)
        .unwrap()
        .clone();
    let afk = db
        .create_channel("AFK", ChannelKind::ChannelVoice, 64)
        .await
        .unwrap();
    let set_afk = |secs| ChannelChanges {
        afk_timeout_secs: Some(secs),
        ..ChannelChanges::default()
    };
    db.update_channel(&lounge.id, &set_afk(300)).await.unwrap();
    let moved = db.update_channel(&afk.id, &set_afk(900)).await.unwrap();
    assert_eq!(moved.unwrap().afk_timeout_secs, 900);
    let afk_channels = |channels: &[ChannelRow]| -> Vec<(String, u32)> {
        channels
            .iter()
            .filter(|c| c.afk_timeout_secs > 0)
            .map(|c| (c.name.clone(), c.afk_timeout_secs))
            .collect()
    };
    assert_eq!(
        afk_channels(&db.list_channels().await.unwrap()),
        [("AFK".to_string(), 900)]
    );
    db.update_channel(&afk.id, &set_afk(0)).await.unwrap();
    assert!(afk_channels(&db.list_channels().await.unwrap()).is_empty());

    assert!(
        db.update_channel("missing", &ChannelChanges::default())
            .await
            .unwrap()
            .is_none()
    );

    // Deleting a channel takes its messages and read markers with it.
    let msg = db
        .create_message(&general.id, &owner.id, "hello", None, &[])
        .await
        .unwrap();
    db.mark_read(&owner.id, &general.id, &msg.id).await.unwrap();
    let deleted = db.delete_channel(&general.id).await.unwrap().unwrap();
    assert_eq!(deleted.name, "general");
    assert!(db.delete_channel(&general.id).await.unwrap().is_none());
    let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(remaining, 0);
    assert!(db.list_read_states(&owner.id).await.unwrap().is_empty());
    assert!(matches!(
        db.list_messages(&general.id, HistoryPage::Newest, 10).await,
        Err(ChatDbError::NotFound(_))
    ));
    assert!(db.find_channel_by_id(&a.id).await.unwrap().is_some());
}

/// The contents of the messages `query` finds.
async fn found(db: &Database, query: &str) -> Vec<String> {
    let (messages, _) = db.search_messages(query, None, 0).await.unwrap();
    messages.into_iter().map(|m| m.content).collect()
}

#[tokio::test]
async fn history_is_listed_around_a_message_and_on_from_it() {
    let dir = tempdir().unwrap();
    let (db, owner) = db_with_owner(dir.path()).await;
    let general = db.list_channels().await.unwrap().remove(0);
    let mut ids = Vec::new();
    for n in 0..9 {
        let msg = db
            .create_message(&general.id, &owner.id, &n.to_string(), None, &[])
            .await
            .unwrap();
        ids.push(msg.id);
    }
    let list = async |page, limit| {
        let history = db.list_messages(&general.id, page, limit).await.unwrap();
        let contents: String = history
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect();
        (contents, history.has_more, history.has_newer)
    };

    let around = |n: usize| HistoryPage::Around(&ids[n]);
    assert_eq!(list(around(4), 4).await, ("3456".into(), true, true));
    assert_eq!(list(around(4), 5).await, ("23456".into(), true, true));
    assert_eq!(list(around(0), 4).await, ("012".into(), false, true));
    assert_eq!(list(around(8), 4).await, ("78".into(), true, false));
    assert_eq!(
        list(around(4), 100).await,
        ("012345678".into(), false, false)
    );

    let after = |n: usize| HistoryPage::After(&ids[n]);
    assert_eq!(list(after(4), 2).await, ("56".into(), false, true));
    assert_eq!(list(after(6), 2).await, ("78".into(), false, false));
    assert_eq!(list(after(8), 2).await, (String::new(), false, false));
    let before = HistoryPage::Before(&ids[4]);
    assert_eq!(list(before, 2).await, ("23".into(), true, false));
    assert_eq!(
        list(HistoryPage::Newest, 2).await,
        ("78".into(), true, false)
    );

    // A deleted message still marks its place.
    db.delete_message(&ids[4], &owner.id, Role::Owner)
        .await
        .unwrap();
    assert_eq!(list(around(4), 4).await, ("2356".into(), true, true));
}

#[tokio::test]
async fn searches_find_messages_by_their_words() {
    let dir = tempdir().unwrap();
    let (db, owner) = db_with_owner(dir.path()).await;
    let general = db.list_channels().await.unwrap().remove(0);
    let other = db
        .create_channel("other", ChannelKind::ChannelText, 0)
        .await
        .unwrap();
    let mention = format!("hey <@{}>, is it ok?", owner.id);
    for (channel, content) in [
        (&general, "Skärmdelning i Malmö"),
        (&general, "The streams' AUDIO stutters"),
        (&other, "audio of the stream: `track_id` don't work"),
        (&general, mention.as_str()),
        (&general, "okay then"),
    ] {
        db.create_message(&channel.id, &owner.id, content, None, &[])
            .await
            .unwrap();
    }

    // Every word, in any order and channel, newest first; longer words that start with them too.
    let both = [
        "audio of the stream: `track_id` don't work",
        "The streams' AUDIO stutters",
    ];
    assert_eq!(found(&db, "stream audio").await, both);
    assert_eq!(found(&db, "Audio STREAM").await, both);
    assert_eq!(found(&db, "audio stutter").await, both[1..]);
    assert!(found(&db, "audio malmö").await.is_empty());
    // Without accents, and words with punctuation in them.
    assert_eq!(found(&db, "malmo").await, ["Skärmdelning i Malmö"]);
    assert_eq!(found(&db, "track_id").await, both[..1]);
    assert_eq!(found(&db, "\"don't\"").await, both[..1]);
    // Short words match whole: not "okay", nor the start of the mentioned member's ID.
    assert_eq!(found(&db, "ok").await, [mention.as_str()]);
    assert!(found(&db, "01").await.is_empty());
    assert!(found(&db, "?!").await.is_empty());

    let long = "a".repeat(MAX_SEARCH_QUERY_CHARS + 1);
    assert!(matches!(
        db.search_messages(&long, None, 0).await,
        Err(ChatDbError::InvalidArgument(_))
    ));
}

#[tokio::test]
async fn searches_continue_page_by_page() {
    let dir = tempdir().unwrap();
    let (db, owner) = db_with_owner(dir.path()).await;
    let general = db.list_channels().await.unwrap().remove(0);
    for n in 0..5 {
        db.create_message(&general.id, &owner.id, &format!("ping {n}"), None, &[])
            .await
            .unwrap();
    }
    let page = async |before: Option<&str>| {
        let (messages, more) = db.search_messages("ping", before, 2).await.unwrap();
        let last = messages.last().map(|m| m.id.clone());
        let contents: Vec<String> = messages.into_iter().map(|m| m.content).collect();
        (contents.join(", "), more, last.unwrap_or_default())
    };
    let (contents, more, last) = page(None).await;
    assert_eq!((contents.as_str(), more), ("ping 4, ping 3", true));
    // The search goes on from a message deleted since.
    db.delete_message(&last, &owner.id, Role::Owner)
        .await
        .unwrap();
    let (contents, more, last) = page(Some(&last)).await;
    assert_eq!((contents.as_str(), more), ("ping 2, ping 1", true));
    let (contents, more, _) = page(Some(&last)).await;
    assert_eq!((contents.as_str(), more), ("ping 0", false));

    assert!(matches!(
        db.search_messages("ping", Some("unknown"), 2).await,
        Err(ChatDbError::NotFound(_))
    ));
}

#[tokio::test]
async fn the_search_index_follows_the_messages() {
    let dir = tempdir().unwrap();
    let (db, owner) = db_with_owner(dir.path()).await;
    let general = db.list_channels().await.unwrap().remove(0);
    let doomed = db
        .create_channel("doomed", ChannelKind::ChannelText, 0)
        .await
        .unwrap();
    let mut sent = Vec::new();
    for (channel, content) in [
        (&doomed, "lost word"),
        (&general, "first word"),
        (&general, "second word"),
        (&general, "third word"),
    ] {
        let msg = db
            .create_message(&channel.id, &owner.id, content, None, &[])
            .await
            .unwrap();
        sent.push(msg.id);
    }

    // An edited message keeps its place, and is no longer found by its old words.
    db.edit_message(&sent[1], &owner.id, "edited word")
        .await
        .unwrap();
    assert!(found(&db, "first").await.is_empty());
    assert_eq!(
        found(&db, "word").await,
        ["third word", "second word", "edited word", "lost word"]
    );

    db.delete_message(&sent[3], &owner.id, Role::Owner)
        .await
        .unwrap();
    db.delete_channel(&doomed.id).await.unwrap();
    let left = ["second word", "edited word"];
    assert_eq!(found(&db, "word").await, left);
    let index_rows = async |db: &Database| -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM message_search")
            .fetch_one(&db.pool)
            .await
            .unwrap()
    };
    assert_eq!(index_rows(&db).await, 2);

    // Rewriting the database renumbers the messages' hidden row IDs, not the index's keys.
    sqlx::query("VACUUM").execute(&db.pool).await.unwrap();
    assert_eq!(found(&db, "word").await, left);

    // A server updated from before there was an index finds the messages it already had.
    for drop in [
        "DROP TRIGGER message_search_on_insert",
        "DROP TRIGGER message_search_on_update",
        "DROP TABLE message_search_keys",
        "DROP TABLE message_search",
        "DELETE FROM _sqlx_migrations WHERE version = 11",
    ] {
        sqlx::query(drop).execute(&db.pool).await.unwrap();
    }
    db.pool.close().await;
    let db = Database::open(&dir.path().join("entmoot.db"))
        .await
        .unwrap();
    assert_eq!(found(&db, "word").await, left);
    assert_eq!(index_rows(&db).await, 2);
}
