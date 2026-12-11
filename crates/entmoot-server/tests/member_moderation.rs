//! Removing and banning members, changing their roles, and listing and revoking invites.

mod common;

use std::time::Duration;

use common::{TestServer, rejection_code};
use entmoot_client_core::{ClientError, ClientIdentity, ClientSession, ServerEvent};
use entmoot_proto::invite::InviteUri;
use entmoot_proto::wire::{AuthErrorCode, ChannelKind, ClientCapabilities, Role, UserInfo};
use tokio::time::timeout;

/// Waits for the first event `f` maps to `Some`, skipping the rest.
async fn next_matching<T>(
    session: &mut ClientSession,
    mut f: impl FnMut(ServerEvent) -> Option<T>,
) -> T {
    loop {
        let event = timeout(Duration::from_secs(5), session.next_event())
            .await
            .expect("timed out waiting for event")
            .expect("event stream closed unexpectedly");
        if let Some(found) = f(event) {
            return found;
        }
    }
}

/// Waits for `user_id` to leave or be removed: who removed them, and whether they were banned.
async fn removal_of(session: &mut ClientSession, user_id: &str) -> (Option<String>, bool) {
    next_matching(session, |event| match event {
        ServerEvent::MemberLeft {
            user_id: left,
            removed_by,
            banned,
        } if left == user_id => Some((removed_by, banned)),
        _ => None,
    })
    .await
}

/// Waits for `user_id` to be pushed with `role`, skipping their earlier profiles (such as their
/// own connection coming online).
async fn wait_role(session: &mut ClientSession, user_id: &str, role: Role) -> UserInfo {
    next_matching(session, |event| match event {
        ServerEvent::UserUpdated(user) if user.id == user_id && user.role == role as i32 => {
            Some(user)
        }
        _ => None,
    })
    .await
}

/// Waits for the server to close `session`'s connection.
async fn wait_closed(session: &mut ClientSession) {
    loop {
        let event = timeout(Duration::from_secs(5), session.next_event())
            .await
            .expect("the server must close the connection");
        if event.is_none() {
            return;
        }
    }
}

/// Connects `identity` at `uri`, expecting the server to refuse it with `code`.
async fn refused_with(uri: &InviteUri, identity: &ClientIdentity, code: AuthErrorCode) {
    let result = ClientSession::connect(uri, identity, "Max", ClientCapabilities::default()).await;
    match result {
        Err(ClientError::AuthRejected { code: got, .. }) => assert_eq!(got, code),
        Err(other) => panic!("expected {code:?}, got {other:?}"),
        Ok(_) => panic!("expected {code:?}, but the server let them in"),
    }
}

/// An admin connected with an admin invite from `owner`.
async fn connect_admin(
    server: &TestServer,
    owner: &mut ClientSession,
    name: &str,
) -> ClientSession {
    let invite = owner.create_invite(Role::Admin, 1, 0).await.unwrap();
    server
        .connect(
            &server.uri(Some(invite.code)),
            &ClientIdentity::generate(),
            name,
        )
        .await
}

#[tokio::test]
async fn removed_members_need_an_invite_and_banned_ones_an_unban_too() {
    let server = TestServer::start("Removals").await;
    let mut owner = server.connect_owner("Olive").await;
    let mut admin = connect_admin(&server, &mut owner, "Ada").await;
    let max_key = ClientIdentity::generate();
    let max_uri = server.invite(&mut owner, 1).await;
    let mut max = server.connect(&max_uri, &max_key, "Max").await;
    let mut mia = server.connect_member(&mut owner, "Mia").await;
    let owner_id = owner.self_user().id.clone();
    let admin_id = admin.self_user().id.clone();
    let max_id = max.self_user().id.clone();

    // Members remove nobody, admins no owners, and nobody themselves.
    assert_eq!(
        rejection_code(mia.remove_member(&max_id, false).await),
        "FORBIDDEN"
    );
    assert_eq!(
        rejection_code(admin.remove_member(&owner_id, false).await),
        "FORBIDDEN"
    );
    assert_eq!(
        rejection_code(admin.remove_member(&admin_id, false).await),
        "INVALID_ARGUMENT"
    );
    assert_eq!(
        rejection_code(admin.remove_member("nobody", false).await),
        "NOT_FOUND"
    );

    // Removed, Max is told who did it and disconnected; everyone else sees him go.
    admin.remove_member(&max_id, false).await.unwrap();
    assert_eq!(
        removal_of(&mut max, &max_id).await,
        (Some(admin_id.clone()), false)
    );
    wait_closed(&mut max).await;
    assert!(max.list_users().await.is_err());
    assert_eq!(
        removal_of(&mut owner, &max_id).await,
        (Some(admin_id.clone()), false)
    );
    assert!(
        !owner
            .list_users()
            .await
            .unwrap()
            .iter()
            .any(|u| u.id == max_id)
    );

    // He needs a new invite, which makes him the same member again.
    refused_with(
        &server.uri(None),
        &max_key,
        AuthErrorCode::AuthErrorInviteRequired,
    )
    .await;
    let mut max = server
        .connect(&server.invite(&mut owner, 1).await, &max_key, "Max")
        .await;
    assert_eq!(max.self_user().id, max_id);

    // Banned, no invite lets him back in.
    admin.remove_member(&max_id, true).await.unwrap();
    assert_eq!(
        removal_of(&mut max, &max_id).await,
        (Some(admin_id.clone()), true)
    );
    wait_closed(&mut max).await;
    let invite = server.invite(&mut owner, 1).await;
    refused_with(&invite, &max_key, AuthErrorCode::AuthErrorBanned).await;

    // Admins see who is banned and by whom; members may not look.
    let bans = admin.list_bans().await.unwrap();
    assert_eq!(bans.len(), 1);
    assert_eq!(
        (
            bans[0].user_id.as_str(),
            bans[0].display_name.as_str(),
            bans[0].banned_by_user_id.as_deref()
        ),
        (max_id.as_str(), "Max", Some(admin_id.as_str()))
    );
    assert_eq!(rejection_code(mia.list_bans().await), "FORBIDDEN");
    assert_eq!(rejection_code(mia.unban(&max_id).await), "FORBIDDEN");

    // Unbanned, the invite that was refused lets him in.
    admin.unban(&max_id).await.unwrap();
    assert_eq!(rejection_code(admin.unban(&max_id).await), "NOT_FOUND");
    assert!(admin.list_bans().await.unwrap().is_empty());
    let max = server.connect(&invite, &max_key, "Max").await;
    assert_eq!(max.self_user().id, max_id);

    max.close().await;
    mia.close().await;
    admin.close().await;
    owner.close().await;
    server.shutdown().await;
}

#[tokio::test]
async fn role_changes_apply_at_once() {
    let server = TestServer::start("Roles").await;
    let mut owner = server.connect_owner("Olive").await;
    let mut admin = connect_admin(&server, &mut owner, "Ada").await;
    let mut max = server.connect_member(&mut owner, "Max").await;
    let mut mia = server.connect_member(&mut owner, "Mia").await;
    let owner_id = owner.self_user().id.clone();
    let admin_id = admin.self_user().id.clone();
    let max_id = max.self_user().id.clone();
    let mia_id = mia.self_user().id.clone();

    // Members change no roles, admins cannot make owners, and nobody changes their own.
    assert_eq!(
        rejection_code(mia.set_member_role(&max_id, Role::Admin).await),
        "FORBIDDEN"
    );
    assert_eq!(
        rejection_code(admin.set_member_role(&max_id, Role::Owner).await),
        "FORBIDDEN"
    );
    assert_eq!(
        rejection_code(owner.set_member_role(&owner_id, Role::Admin).await),
        "INVALID_ARGUMENT"
    );

    // An admin makes Max an admin: everyone is told, and he can manage channels at once.
    let promoted = admin.set_member_role(&max_id, Role::Admin).await.unwrap();
    assert_eq!((promoted.role, promoted.online), (Role::Admin as i32, true));
    assert!(wait_role(&mut mia, &max_id, Role::Admin).await.online);
    wait_role(&mut max, &max_id, Role::Admin).await;
    max.create_channel("ops", ChannelKind::ChannelText, 0)
        .await
        .unwrap();

    // Admins cannot change other admins.
    assert_eq!(
        rejection_code(admin.set_member_role(&max_id, Role::Member).await),
        "FORBIDDEN"
    );
    assert_eq!(
        rejection_code(max.remove_member(&admin_id, false).await),
        "FORBIDDEN"
    );

    // The owner demotes Ada, who loses admin requests without reconnecting.
    owner
        .set_member_role(&admin_id, Role::Member)
        .await
        .unwrap();
    wait_role(&mut admin, &admin_id, Role::Member).await;
    assert_eq!(
        rejection_code(
            admin
                .create_channel("nope", ChannelKind::ChannelText, 0)
                .await
        ),
        "FORBIDDEN"
    );
    assert_eq!(rejection_code(admin.list_invites().await), "FORBIDDEN");
    assert_eq!(
        rejection_code(admin.remove_member(&mia_id, false).await),
        "FORBIDDEN"
    );

    // A second owner may demote the first, who then has no say over them.
    owner.set_member_role(&max_id, Role::Owner).await.unwrap();
    max.set_member_role(&owner_id, Role::Member).await.unwrap();
    assert_eq!(
        rejection_code(owner.set_member_role(&max_id, Role::Member).await),
        "FORBIDDEN"
    );

    mia.close().await;
    max.close().await;
    admin.close().await;
    owner.close().await;
    server.shutdown().await;
}

#[tokio::test]
async fn invites_are_listed_up_to_the_callers_role_and_revoked() {
    let server = TestServer::start("Invites").await;
    let mut owner = server.connect_owner("Olive").await;
    let mut admin = connect_admin(&server, &mut owner, "Ada").await;
    let mut max = server.connect_member(&mut owner, "Max").await;
    let admin_id = admin.self_user().id.clone();

    let for_owners = owner.create_invite(Role::Owner, 1, 0).await.unwrap();
    let for_admins = owner.create_invite(Role::Admin, 0, 3600).await.unwrap();
    let for_members = admin.create_invite(Role::Member, 5, 0).await.unwrap();

    // Used-up invites are not listed, and admins do not see invites for owners.
    let codes = |invites: &[entmoot_proto::wire::InviteInfo]| {
        let mut codes: Vec<String> = invites.iter().map(|i| i.code.clone()).collect();
        codes.sort();
        codes
    };
    let mut expected = vec![for_admins.code.clone(), for_members.code.clone()];
    expected.sort();
    let listed = admin.list_invites().await.unwrap();
    assert_eq!(codes(&listed.invites), expected);
    assert_eq!(
        (listed.public_host.as_str(), listed.public_port),
        ("127.0.0.1", u32::from(server.port()))
    );
    let by_admin = listed
        .invites
        .iter()
        .find(|i| i.code == for_members.code)
        .unwrap();
    assert_eq!(
        (
            by_admin.max_uses,
            by_admin.uses,
            by_admin.created_by_user_id.as_deref()
        ),
        (5, 0, Some(admin_id.as_str()))
    );
    expected.push(for_owners.code.clone());
    expected.sort();
    assert_eq!(
        codes(&owner.list_invites().await.unwrap().invites),
        expected
    );
    assert_eq!(rejection_code(max.list_invites().await), "FORBIDDEN");

    // Only owners revoke invites for owners; a revoked invite lets nobody in.
    assert_eq!(
        rejection_code(admin.revoke_invite(&for_owners.code).await),
        "FORBIDDEN"
    );
    assert_eq!(
        rejection_code(max.revoke_invite(&for_members.code).await),
        "FORBIDDEN"
    );
    admin.revoke_invite(&for_members.code).await.unwrap();
    assert_eq!(
        rejection_code(admin.revoke_invite(&for_members.code).await),
        "NOT_FOUND"
    );
    refused_with(
        &server.uri(Some(for_members.code)),
        &ClientIdentity::generate(),
        AuthErrorCode::AuthErrorInvalidInvite,
    )
    .await;
    owner.revoke_invite(&for_owners.code).await.unwrap();
    assert_eq!(
        codes(&owner.list_invites().await.unwrap().invites),
        [for_admins.code]
    );

    max.close().await;
    admin.close().await;
    owner.close().await;
    server.shutdown().await;
}
