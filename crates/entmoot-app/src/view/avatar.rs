//! Member avatars: their picture once it has loaded, or else their initial on a colour of their
//! own.

use entmoot_proto::blob::BlobHash;
use iced::widget::{Space, container, image, stack, text};
use iced::{Color, Element};

use crate::attachments::ImageSlot;
use crate::{ConnectedServerState, Message, theme};

/// The avatar of member `user_id`, called `name`, `size` pixels wide. Someone who is no longer
/// a member gets their initial.
pub(super) fn member_avatar<'a>(
    conn: &ConnectedServerState,
    user_id: &str,
    name: &str,
    size: f32,
) -> Element<'a, Message> {
    faded_member_avatar(conn, user_id, name, size, 1.0)
}

/// [`member_avatar`] drawn at `opacity`, such as for a member who is offline.
pub(super) fn faded_member_avatar<'a>(
    conn: &ConnectedServerState,
    user_id: &str,
    name: &str,
    size: f32,
    opacity: f32,
) -> Element<'a, Message> {
    let picture = conn
        .users
        .iter()
        .find(|u| u.id == user_id)
        .and_then(|u| u.avatar_hash.as_deref())
        .and_then(|hash| BlobHash::parse(hash).ok())
        .and_then(|hash| match conn.images.get(&hash) {
            Some(ImageSlot::Ready(image)) => Some(image.first()),
            _ => None,
        });
    faded_avatar(picture, user_id, name, size, opacity)
}

/// A round avatar `size` pixels wide: `picture`, or else the initial of `name` on a colour
/// picked from `seed`.
pub(super) fn avatar<'a>(
    picture: Option<&image::Handle>,
    seed: &str,
    name: &str,
    size: f32,
) -> Element<'a, Message> {
    faded_avatar(picture, seed, name, size, 1.0)
}

/// [`avatar`] drawn at `opacity`.
fn faded_avatar<'a>(
    picture: Option<&image::Handle>,
    seed: &str,
    name: &str,
    size: f32,
    opacity: f32,
) -> Element<'a, Message> {
    if let Some(handle) = picture {
        return image(handle.clone())
            .width(size)
            .height(size)
            .border_radius(size / 2.0)
            .opacity(opacity)
            .into();
    }
    let initial: String = name
        .chars()
        .find(|c| c.is_alphanumeric())
        .map_or_else(|| "?".to_string(), |c| c.to_uppercase().collect());
    let color = theme::avatar_color(seed);
    container(text(initial).size(size * 0.45).color(Color {
        a: opacity,
        ..theme::TEXT_PRIMARY
    }))
    .center(size)
    .style(theme::avatar_placeholder_style(Color {
        a: color.a * opacity,
        ..color
    }))
    .into()
}

/// `avatar` in a ring that turns green while its owner speaks.
pub(super) fn with_speaking_ring(
    avatar: Element<'_, Message>,
    speaking: bool,
) -> Element<'_, Message> {
    container(avatar)
        .padding(2)
        .style(theme::avatar_ring_style(speaking))
        .into()
}

/// `avatar`, `size` pixels wide, with a dot in its corner saying whether its owner is online,
/// for an avatar on the sidebar's background.
pub(super) fn with_presence_dot(
    avatar: Element<'_, Message>,
    size: f32,
    online: bool,
) -> Element<'_, Message> {
    with_presence_dot_on(
        avatar,
        size,
        online,
        (size * 0.38).round(),
        theme::BG_SIDEBAR,
    )
}

/// `avatar`, `size` pixels wide, with a dot `dot_size` pixels wide in its corner saying whether
/// its owner is online, ringed in `background`, the colour the avatar is shown on.
pub(super) fn with_presence_dot_on(
    avatar: Element<'_, Message>,
    size: f32,
    online: bool,
    dot_size: f32,
    background: Color,
) -> Element<'_, Message> {
    let dot = container(Space::new().width(dot_size).height(dot_size))
        .style(theme::presence_dot_style(online, background));
    stack![avatar, container(dot).align_right(size).align_bottom(size),].into()
}
