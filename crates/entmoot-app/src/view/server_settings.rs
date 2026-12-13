//! Server Settings: the viewed server's overview, its members, its soundboard, and its invites
//! and bans, one page at a time, picked from the list the sidebar shows while they are open. The pages are built
//! from the settings' header, cards and rows (see `settings`), so the two read alike.

use std::cmp::Reverse;
use std::time::{SystemTime, UNIX_EPOCH};

use entmoot_client_core::ListedInvite;
use entmoot_proto::wire::{BanInfo, Role, SoundboardSoundInfo, UserInfo};
use entmoot_proto::{MAX_SOUNDBOARD_DURATION_MS, MAX_SOUNDBOARD_SOUNDS, is_valid_soundboard_name};
use iced::widget::text::Wrapping;
use iced::widget::{
    Column, Row, Space, button, column, container, image, row, scrollable, text, text_input,
    tooltip,
};
use iced::{Alignment, Color, Element, Font, Length, Padding};

use super::chat::OFFLINE_OPACITY;
use super::icons::{self, Icon};
use super::profile::{moderation_button, role_label, role_picker, short_key};
use super::settings::{
    BODY_SIZE, NOTE_SIZE, card, card_with_header, header_with, indented, indented_note, nav_item,
    page_header, secondary_button, setting_row, settings_page,
};
use super::sidebar::server_monogram;
use super::soundboard::format_duration_ms;
use super::{CHANNEL_LIST_SPACING, avatar, hairline, with_tooltip};
use crate::chat::format_timestamp_ms;
use crate::emoji::{self, EMOJI_FONT, EmojiTab};
use crate::state::INVITE_EXPIRY_PRESETS_SECS;
use crate::{
    CLIP_ICON_SEARCH_ID, CLIP_RENAME_INPUT_ID, ClipIconPicker, ClipIconTarget, ClipRename,
    ConnectedServerState, EntmootApp, Message, ServerSettings, ServerSettingsPage, theme,
};

/// Side of the square slot holding a clip's emoji in Server Settings, and of each emoji button
/// in the clip icon picker.
const CLIP_ICON_SLOT: f32 = 32.0;
/// Text size of a clip's emoji in Server Settings.
const CLIP_EMOJI_SIZE: f32 = 18.0;
/// Side of a tab button of the clip icon picker.
const EMOJI_TAB_SIZE: f32 = 28.0;
/// Tallest the clip icon picker's emoji grid grows before it scrolls.
const EMOJI_GRID_MAX_HEIGHT: f32 = 216.0;

/// Width of the server's picture on the Overview page.
const SERVER_AVATAR_SIZE: f32 = 64.0;
/// Width of an avatar in the member and ban lists.
const LIST_AVATAR_SIZE: f32 = 32.0;
/// Width of the online dot on an avatar in the member list.
const PRESENCE_DOT_SIZE: f32 = 12.0;
/// Space between the rows of the member list.
const LIST_SPACING: f32 = 6.0;
/// Space above and below the hairline between two invites or two bans.
const LIST_ROW_GAP: f32 = 8.0;
/// Width of the field filtering the member or clip list.
const LIST_FILTER_WIDTH: f32 = 200.0;
/// Width of the icon over an empty list.
const EMPTY_ICON_SIZE: f32 = 32.0;
/// Bytes of the certificate fingerprint on each of its lines, so it fits beside its label.
const FINGERPRINT_BYTES_PER_LINE: usize = 16;

/// The name of `page`, in the sidebar and above the page.
fn page_title(page: ServerSettingsPage) -> &'static str {
    match page {
        ServerSettingsPage::Overview => "Overview",
        ServerSettingsPage::Members => "Members",
        ServerSettingsPage::Soundboard => "Soundboard",
        ServerSettingsPage::InvitesAndBans => "Invites & Bans",
    }
}

/// The line under `page`'s title, for the server called `server_name`.
fn page_description(page: ServerSettingsPage, server_name: &str) -> String {
    match page {
        ServerSettingsPage::Overview => format!(
            "How {server_name} appears to its members, and the address and certificate you \
             connect to."
        ),
        ServerSettingsPage::Members => {
            format!("Everyone who has joined {server_name}, and the role each holds.")
        }
        ServerSettingsPage::Soundboard => format!(
            "Short clips anyone in a voice channel on {server_name} can play to everyone there."
        ),
        ServerSettingsPage::InvitesAndBans => {
            format!("Who can still join {server_name} with an invite, and who never can.")
        }
    }
}

/// The icon beside `page`'s name in the sidebar.
fn page_icon(page: ServerSettingsPage) -> Icon {
    match page {
        ServerSettingsPage::Overview => Icon::Server,
        ServerSettingsPage::Members => Icon::Users,
        ServerSettingsPage::Soundboard => Icon::AudioLines,
        ServerSettingsPage::InvitesAndBans => Icon::Shield,
    }
}

/// The sidebar's title while `conn`'s settings are open: a muted eyebrow over the server's name,
/// which tells them from the settings.
pub(super) fn view_server_settings_title(conn: &ConnectedServerState) -> Element<'_, Message> {
    column![
        text("SERVER SETTINGS").size(11).color(theme::TEXT_MUTED),
        container(
            text(&conn.server_name)
                .size(16)
                .color(theme::TEXT_PRIMARY)
                .wrapping(Wrapping::None),
        )
        .width(Length::Fill)
        .clip(true),
    ]
    .spacing(2)
    .into()
}

/// The pages of `conn`'s settings, listed in the sidebar while they are open, with `current`
/// highlighted. Invites & Bans is listed for Admins and Owners only.
pub(super) fn view_server_settings_nav<'a>(
    conn: &ConnectedServerState,
    current: ServerSettingsPage,
) -> Element<'a, Message> {
    let can_manage = conn.can_manage_channels();
    Column::with_children(
        ServerSettingsPage::ALL
            .into_iter()
            .filter(|&page| can_manage || page != ServerSettingsPage::InvitesAndBans)
            .map(|page| {
                nav_item(
                    page_icon(page),
                    page_title(page),
                    page == current,
                    Message::ShowServerSettings(page),
                )
            }),
    )
    .spacing(CHANNEL_LIST_SPACING)
    .into()
}

impl EntmootApp {
    /// `conn`'s settings, at the page `settings` shows.
    pub(super) fn view_server_settings<'a>(
        &'a self,
        conn: &'a ConnectedServerState,
        settings: &'a ServerSettings,
    ) -> Element<'a, Message> {
        let page = settings.page;
        let header = page_header(
            page_title(page),
            page_description(page, &conn.server_name),
            Message::CloseServerSettings,
        );
        let cards = match page {
            ServerSettingsPage::Overview => vec![
                self.view_server_profile_card(conn),
                view_connection_card(conn),
            ],
            ServerSettingsPage::Members => vec![view_members_card(conn, &settings.filter)],
            ServerSettingsPage::Soundboard => {
                let picker = settings.clip_icon_picker.as_ref();
                vec![
                    view_clips_card(
                        conn,
                        &settings.filter,
                        settings.clip_rename.as_ref(),
                        picker,
                    ),
                    view_add_clip_card(conn, picker),
                ]
            }
            ServerSettingsPage::InvitesAndBans => vec![
                view_invites_card(
                    conn,
                    settings.invites.as_deref(),
                    settings.invite_expiry_secs,
                ),
                view_bans_card(conn, settings.bans.as_deref()),
            ],
        };
        settings_page(header, cards)
    }

    /// The server's picture and name, how many are on it and our role there, with buttons
    /// changing and removing the picture for Admins and Owners.
    fn view_server_profile_card<'a>(
        &'a self,
        conn: &'a ConnectedServerState,
    ) -> Element<'a, Message> {
        let picture: Element<'a, Message> =
            match self.server_avatars.get(&(conn.host.clone(), conn.port)) {
                Some(handle) => image(handle.clone())
                    .width(SERVER_AVATAR_SIZE)
                    .height(SERVER_AVATAR_SIZE)
                    .border_radius(SERVER_AVATAR_SIZE / 4.0)
                    .into(),
                None => container(text(server_monogram(&conn.server_name)).size(22))
                    .center(SERVER_AVATAR_SIZE)
                    .style(theme::server_badge_style)
                    .into(),
            };
        let our_role = match Role::try_from(conn.self_user.role).unwrap_or(Role::Member) {
            Role::Owner => "an Owner",
            Role::Admin => "an Admin",
            Role::Member => "a Member",
        };
        let mut details = column![
            text(&conn.server_name).size(16).color(theme::TEXT_PRIMARY),
            text(format!(
                "{} · {} online · You are {our_role}",
                member_count(conn.users.len()),
                conn.users.iter().filter(|u| u.online).count(),
            ))
            .size(NOTE_SIZE)
            .color(theme::TEXT_MUTED),
        ]
        .spacing(2);
        if conn.can_manage_channels() {
            let mut buttons =
                row![secondary_button("Choose Image…", Message::PickServerAvatar)].spacing(8);
            if conn.server_avatar_hash.is_some() {
                buttons = buttons.push(
                    button(text("Remove").size(12))
                        .padding([5, 10])
                        .style(theme::ghost_danger_button)
                        .on_press(Message::RemoveServerAvatar),
                );
            }
            details = details.push(Space::new().height(6)).push(buttons).push(
                text(
                    "Shown in every member's server list. The middle square of the image is used.",
                )
                .size(NOTE_SIZE)
                .color(theme::TEXT_MUTED),
            );
        }
        card(
            "Server Profile",
            column![
                row![picture, details]
                    .spacing(16)
                    .align_y(Alignment::Center)
            ],
        )
    }
}

/// The server's address, and the fingerprint of its certificate, each copied when clicked.
fn view_connection_card(conn: &ConnectedServerState) -> Element<'_, Message> {
    let hex = conn.fingerprint.to_colon_hex();
    let bytes: Vec<&str> = hex.split(':').collect();
    let lines: Vec<String> = bytes
        .chunks(FINGERPRINT_BYTES_PER_LINE)
        .map(|line| line.join(":"))
        .collect();
    card(
        "Connection",
        column![
            setting_row(
                "Address",
                copyable(
                    text(format!("{}:{}", conn.host, conn.port)).size(BODY_SIZE),
                    Message::CopyServerAddress,
                    "Copy address",
                ),
            ),
            setting_row(
                "TLS Fingerprint",
                copyable(
                    text(lines.join("\n")).size(12).font(Font::MONOSPACE),
                    Message::CopyServerFingerprint,
                    "Copy fingerprint",
                ),
            ),
            indented_note(
                "Pinned when you first connected: the connection is refused if the server ever \
                 presents another certificate.",
            ),
        ],
    )
}

/// `value` with a copy icon after it, sending `on_press` to copy it when clicked, and `tip` while
/// hovered.
fn copyable<'a>(
    value: impl Into<Element<'a, Message>>,
    on_press: Message,
    tip: &'a str,
) -> Element<'a, Message> {
    let value = button(
        row![
            value.into(),
            icons::icon(Icon::Copy, 12.0, theme::TEXT_MUTED)
        ]
        .spacing(8)
        .align_y(Alignment::Center),
    )
    .padding(0)
    .style(theme::copyable_text_button)
    .on_press(on_press);
    with_tooltip(value, tip, tooltip::Position::Top)
}

/// Everyone on the server whose name contains `filter`, Owners first, then Admins, then
/// Members, the online before the offline.
fn view_members_card<'a>(conn: &'a ConnectedServerState, filter: &'a str) -> Element<'a, Message> {
    let search = text_input("Search members", filter)
        .on_input(Message::ServerSettingsFilterChanged)
        .size(BODY_SIZE)
        .padding([6, 10])
        .width(LIST_FILTER_WIDTH);
    let query = filter.trim().to_lowercase();
    let mut members: Vec<&UserInfo> = conn
        .users
        .iter()
        .filter(|u| query.is_empty() || u.display_name.to_lowercase().contains(&query))
        .collect();
    members.sort_by_cached_key(|u| (Reverse(u.role), !u.online, u.display_name.to_lowercase()));

    let list: Element<'a, Message> = if members.is_empty() {
        let note = if query.is_empty() {
            "No members are listed yet.".to_string()
        } else {
            format!("No member's name contains “{}”.", filter.trim())
        };
        empty_state(Some(Icon::Users), note)
    } else {
        Column::with_children(members.into_iter().map(|u| member_row(conn, u)))
            .spacing(LIST_SPACING)
            .into()
    };
    let online = conn.users.iter().filter(|u| u.online).count();
    card_with_header(
        header_with(
            "Members",
            format!("{} · {online} online", member_count(conn.users.len())),
            search,
        ),
        column![list],
    )
}

/// Member `user` in the member list: their avatar, name, role and whether they are online,
/// opening their profile when clicked; then the roles we may give them, and buttons removing
/// and banning them where we may.
fn member_row<'a>(conn: &'a ConnectedServerState, user: &'a UserInfo) -> Element<'a, Message> {
    let opacity = if user.online { 1.0 } else { OFFLINE_OPACITY };
    let face = avatar::with_presence_dot_on(
        avatar::faded_member_avatar(
            conn,
            &user.id,
            &user.display_name,
            LIST_AVATAR_SIZE,
            opacity,
        ),
        LIST_AVATAR_SIZE,
        user.online,
        PRESENCE_DOT_SIZE,
        theme::BG_CARD,
    );
    let mut standing = format!(
        "{} · {}",
        role_label(user.role),
        if user.online { "Online" } else { "Offline" }
    );
    if user.id == conn.self_user.id {
        standing.push_str(" · You");
    }
    let identity = button(
        row![
            face,
            column![
                text(&user.display_name).size(BODY_SIZE).color(Color {
                    a: opacity,
                    ..theme::TEXT_PRIMARY
                }),
                text(standing).size(NOTE_SIZE).color(theme::TEXT_MUTED),
            ]
            .spacing(2),
        ]
        .spacing(10)
        .align_y(Alignment::Center),
    )
    .width(Length::Fill)
    .padding([4, 6])
    .style(theme::channel_button(false))
    .on_press(Message::ShowProfile(Some(user.id.clone())));

    let mut member = Row::new()
        .spacing(8)
        .align_y(Alignment::Center)
        .push(identity);
    let roles = conn.assignable_roles(&user.id);
    if !roles.is_empty() {
        member = member.push(role_picker(&user.id, user.role, roles));
    }
    if conn.can_manage_member(&user.id) {
        // Both ask first. Ban, which lasts, shows its weight at rest in Revoke's muted red.
        let ask = |ban| Message::AskRemoveMember {
            user_id: user.id.clone(),
            ban,
        };
        member = member
            .push(moderation_button(
                "Remove",
                theme::ghost_danger_button,
                ask(false),
            ))
            .push(moderation_button(
                "Ban",
                theme::soft_danger_button,
                ask(true),
            ));
    }
    member.into()
}

/// The server's clips whose names contain `filter`, each with a button previewing it, and ones
/// changing its icon, renaming and deleting it where we may; the clip `rename` names shows its
/// name field instead, and the one `picker` picks an icon for shows the emoji picker under it.
fn view_clips_card<'a>(
    conn: &'a ConnectedServerState,
    filter: &'a str,
    rename: Option<&'a ClipRename>,
    picker: Option<&'a ClipIconPicker>,
) -> Element<'a, Message> {
    let search = text_input("Search clips", filter)
        .on_input(Message::ServerSettingsFilterChanged)
        .size(BODY_SIZE)
        .padding([6, 10])
        .width(LIST_FILTER_WIDTH);
    let query = filter.trim().to_lowercase();
    let clips: Vec<&SoundboardSoundInfo> = conn
        .soundboard_sounds
        .iter()
        .filter(|s| query.is_empty() || s.name.to_lowercase().contains(&query))
        .collect();
    let list = if clips.is_empty() {
        let note = if query.is_empty() {
            "No clips yet. Add the first one below.".to_string()
        } else {
            format!("No clip's name contains “{}”.", filter.trim())
        };
        empty_state(Some(Icon::AudioLines), note)
    } else {
        hairline_list(clips.into_iter().map(|sound| {
            let renaming = rename.filter(|r| r.sound_id == sound.id);
            let picking = picker.filter(
                |p| matches!(&p.target, ClipIconTarget::Clip(sound_id) if *sound_id == sound.id),
            );
            clip_row(conn, sound, renaming, picking)
        }))
    };
    card_with_header(
        header_with(
            "Clips",
            format!(
                "{} of {MAX_SOUNDBOARD_SOUNDS} clips",
                conn.soundboard_sounds.len()
            ),
            search,
        ),
        column![list],
    )
}

/// Clip `sound` in the clip list: a button previewing it, its emoji, its name, length and who
/// added it, and buttons renaming and deleting it where we may, where its emoji is also a button
/// opening the emoji picker. While `rename` holds it, its name is a field with buttons saving
/// and cancelling the new name; while `picker` is open for it, the picker is under it.
fn clip_row<'a>(
    conn: &'a ConnectedServerState,
    sound: &'a SoundboardSoundInfo,
    rename: Option<&'a ClipRename>,
    picker: Option<&'a ClipIconPicker>,
) -> Element<'a, Message> {
    let added_by = match &sound.created_by_user_id {
        Some(id) => member_name(conn, id),
        None => "a former member",
    };
    let details = text(format!(
        "{} · Added by {added_by}",
        format_duration_ms(sound.duration_ms)
    ))
    .size(NOTE_SIZE)
    .color(theme::TEXT_MUTED);
    let can_manage = conn.can_manage_soundboard_sound(sound);
    let icon = clip_icon_slot(
        &sound.emoji,
        can_manage.then(|| ClipIconTarget::Clip(sound.id.clone())),
        picker.is_some(),
    );
    let clip = match rename.filter(|_| can_manage) {
        Some(rename) => clip_rename_row(sound, rename, icon, details),
        None => clip_summary_row(sound, can_manage, icon, details),
    };
    match picker.filter(|_| can_manage) {
        Some(picker) => column![clip, clip_icon_picker(picker, &sound.emoji)]
            .spacing(10)
            .into(),
        None => clip,
    }
}

/// Clip `sound` in the clip list while not renamed: a button previewing it, its `icon`, its name
/// over `details`, and, if we `can_manage` it, buttons renaming and deleting it.
fn clip_summary_row<'a>(
    sound: &'a SoundboardSoundInfo,
    can_manage: bool,
    icon: Element<'a, Message>,
    details: text::Text<'a>,
) -> Element<'a, Message> {
    let mut clip = row![
        preview_button(&sound.id),
        icon,
        column![
            text(&sound.name).size(BODY_SIZE).color(theme::TEXT_PRIMARY),
            details,
        ]
        .spacing(2),
        Space::new().width(Length::Fill),
    ]
    .spacing(10)
    .align_y(Alignment::Center);
    if can_manage {
        clip = clip
            .push(
                button(text("Rename").size(12))
                    .padding([5, 10])
                    .style(theme::toggle_button(false, false))
                    .on_press(Message::StartRenameSoundboardSound(sound.id.clone())),
            )
            .push(
                button(text("Delete").size(12))
                    .padding([5, 10])
                    .style(theme::soft_danger_button)
                    .on_press(Message::DeleteSoundboardSound(sound.id.clone())),
            );
    }
    clip.into()
}

/// Clip `sound` while it is renamed: its `icon`, its name field over `details`, Save (when the
/// typed name is valid and new) and Cancel. Enter saves a valid name, or just closes on an
/// unchanged one.
fn clip_rename_row<'a>(
    sound: &'a SoundboardSoundInfo,
    rename: &'a ClipRename,
    icon: Element<'a, Message>,
    details: text::Text<'a>,
) -> Element<'a, Message> {
    let typed = rename.draft.trim();
    let valid = is_valid_soundboard_name(typed);
    let can_save = valid && typed != sound.name;
    let mut name = text_input("Clip name", &rename.draft)
        .id(CLIP_RENAME_INPUT_ID)
        .on_input(Message::RenameSoundboardDraftChanged)
        .size(BODY_SIZE)
        .padding([6, 10])
        .width(Length::Fill);
    if valid {
        name = name.on_submit(Message::SubmitRenameSoundboardSound);
    }
    let save = if can_save {
        button(text("Save").size(12))
            .padding([5, 14])
            .style(theme::primary_button(false))
            .on_press(Message::SubmitRenameSoundboardSound)
    } else {
        button(text("Save").size(12))
            .padding([5, 14])
            .style(theme::toggle_button(false, false))
    };
    row![
        preview_button(&sound.id),
        icon,
        column![name, details].spacing(4).width(Length::Fill),
        save,
        button(text("Cancel").size(12))
            .padding([5, 10])
            .style(theme::toggle_button(false, false))
            .on_press(Message::CancelRenameSoundboardSound),
    ]
    .spacing(10)
    .align_y(Alignment::Center)
    .into()
}

/// The square slot holding a clip's `emoji` (empty for none). With a `target`, it is a button
/// opening (or, while `open`, closing) the emoji picker for it, showing a smiley while there is
/// no emoji.
fn clip_icon_slot<'a>(
    emoji: &'a str,
    target: Option<ClipIconTarget>,
    open: bool,
) -> Element<'a, Message> {
    let face: Element<'a, Message> = if !emoji.is_empty() {
        text(emoji)
            .font(EMOJI_FONT)
            .size(CLIP_EMOJI_SIZE)
            .wrapping(Wrapping::None)
            .into()
    } else if target.is_some() {
        icons::icon(Icon::SmilePlus, 16.0, theme::TEXT_MUTED).into()
    } else {
        Space::new().into()
    };
    let face = container(face)
        .center(Length::Fixed(CLIP_ICON_SLOT))
        .clip(true);
    let Some(target) = target else {
        return face.into();
    };
    with_tooltip(
        button(face)
            .padding(0)
            .style(theme::icon_button(open))
            .on_press(Message::ToggleClipIconPicker(target)),
        if emoji.is_empty() {
            "Add an icon"
        } else {
            "Change icon"
        },
        tooltip::Position::Top,
    )
}

/// The emoji picker `picker`, with the clip's `current` emoji (empty for none) highlighted: a
/// search field (and a button removing the icon when there is one), the tabs, and the shown
/// tab's emoji, or, while the search is not blank, the emoji it finds.
fn clip_icon_picker<'a>(picker: &'a ClipIconPicker, current: &str) -> Element<'a, Message> {
    let searching = !picker.search.trim().is_empty();
    let mut top = row![
        text_input("Search emoji", &picker.search)
            .id(CLIP_ICON_SEARCH_ID)
            .on_input(Message::ClipIconSearchChanged)
            .on_submit(Message::SubmitClipIconSearch)
            .size(BODY_SIZE)
            .padding([6, 10])
            .width(Length::Fill),
    ]
    .spacing(8)
    .align_y(Alignment::Center);
    if !current.is_empty() {
        top = top.push(
            button(text("Remove Icon").size(12))
                .padding([5, 10])
                .style(theme::soft_danger_button)
                .on_press(Message::PickClipIcon(String::new())),
        );
    }

    let tabs = EmojiTab::all().fold(Row::new().spacing(2), |tabs, tab| {
        tabs.push(with_tooltip(
            button(
                container(text(tab.icon()).font(EMOJI_FONT).size(15))
                    .center(Length::Fixed(EMOJI_TAB_SIZE)),
            )
            .padding(0)
            .style(theme::icon_button(!searching && tab == picker.tab))
            .on_press(Message::ClipIconTabPicked(tab)),
            tab.label(),
            tooltip::Position::Top,
        ))
    });

    let shown = if searching {
        emoji::search(&picker.search)
    } else {
        picker.tab.emojis()
    };
    let grid: Element<'a, Message> = if shown.is_empty() {
        text(format!("No emoji match “{}”.", picker.search.trim()))
            .size(NOTE_SIZE)
            .color(theme::TEXT_MUTED)
            .into()
    } else {
        let buttons = shown
            .into_iter()
            .fold(Row::new().spacing(4), |grid, emoji| {
                grid.push(
                    button(
                        container(text(emoji).font(EMOJI_FONT).size(CLIP_EMOJI_SIZE))
                            .center(Length::Fixed(CLIP_ICON_SLOT)),
                    )
                    .padding(0)
                    .style(theme::icon_button(emoji == current))
                    .on_press(Message::PickClipIcon(emoji.to_owned())),
                )
            });
        container(
            scrollable(buttons.wrap().vertical_spacing(4))
                .height(Length::Shrink)
                .width(Length::Fill),
        )
        .max_height(EMOJI_GRID_MAX_HEIGHT)
        .width(Length::Fill)
        .into()
    };

    container(column![top, tabs, grid].spacing(10))
        .padding(10)
        .width(Length::Fill)
        .style(theme::composer_style)
        .into()
}

/// A button playing clip `sound_id` to us alone.
pub(super) fn preview_button<'a>(sound_id: &str) -> Element<'a, Message> {
    with_tooltip(
        button(icons::icon(Icon::Headphones, 15.0, theme::ICON))
            .padding(6)
            .style(theme::icon_button(false))
            .on_press(Message::PreviewSoundboardSound(sound_id.to_string())),
        "Preview",
        tooltip::Position::Top,
    )
}

/// The form adding a clip: an audio file, the emoji and the name it is shown by, with the emoji
/// picker under its emoji while `picker` is open for it.
fn view_add_clip_card<'a>(
    conn: &'a ConnectedServerState,
    picker: Option<&'a ClipIconPicker>,
) -> Element<'a, Message> {
    let header = header_with(
        "Add a Clip",
        format!(
            "MP3, WAV, OGG or FLAC, up to {} seconds.",
            MAX_SOUNDBOARD_DURATION_MS / 1_000,
        ),
        Space::new(),
    );
    if conn.soundboard_sounds.len() >= MAX_SOUNDBOARD_SOUNDS {
        return card_with_header(
            header,
            column![
                text(format!(
                    "The soundboard is full ({MAX_SOUNDBOARD_SOUNDS} clips). Delete a clip to \
                     add another."
                ))
                .size(NOTE_SIZE)
                .color(theme::TEXT_MUTED)
            ],
        );
    }

    let uploading = conn.soundboard_uploading;
    let mut choose = button(
        row![
            icons::icon(Icon::AudioLines, 13.0, theme::TEXT_PRIMARY),
            text("Choose Audio…").size(12),
        ]
        .spacing(6)
        .align_y(Alignment::Center),
    )
    .padding([5, 10])
    .style(theme::toggle_button(false, false));
    if !uploading {
        choose = choose.on_press(Message::PickSoundboardFile);
    }
    let chosen = conn
        .soundboard_pending_file
        .as_ref()
        .and_then(|path| path.file_name())
        .and_then(|name| name.to_str());
    let file = row![
        choose,
        container(
            text(chosen.unwrap_or("No file chosen"))
                .size(BODY_SIZE)
                .color(if chosen.is_some() {
                    theme::TEXT_PRIMARY
                } else {
                    theme::TEXT_MUTED
                })
                .wrapping(Wrapping::None),
        )
        .width(Length::Fill)
        .clip(true),
    ]
    .spacing(10)
    .align_y(Alignment::Center);

    let can_submit = !uploading
        && chosen.is_some()
        && is_valid_soundboard_name(conn.soundboard_name_input.trim());
    let mut name = text_input("Clip name", &conn.soundboard_name_input)
        .size(BODY_SIZE)
        .padding([6, 10])
        .width(Length::Fill);
    if !uploading {
        name = name.on_input(Message::SoundboardNameChanged);
        if can_submit {
            name = name.on_submit(Message::SubmitSoundboardSound);
        }
    }
    let label = if uploading {
        "Uploading…"
    } else {
        "Add Clip"
    };
    let add = if can_submit {
        button(text(label).size(12))
            .padding([5, 14])
            .style(theme::primary_button(false))
            .on_press(Message::SubmitSoundboardSound)
    } else {
        button(text(label).size(12))
            .padding([5, 14])
            .style(theme::toggle_button(false, false))
    };
    let picker = picker.filter(|p| p.target == ClipIconTarget::NewClip && !uploading);
    let icon = row![
        clip_icon_slot(
            &conn.soundboard_emoji_input,
            (!uploading).then_some(ClipIconTarget::NewClip),
            picker.is_some(),
        ),
        text("Optional. Shown on the clip's tile, to find it at a glance.")
            .size(NOTE_SIZE)
            .color(theme::TEXT_MUTED),
    ]
    .spacing(10)
    .align_y(Alignment::Center);
    let mut form = column![setting_row("Audio File", file), setting_row("Icon", icon),];
    if let Some(picker) = picker {
        form = form.push(indented(clip_icon_picker(
            picker,
            &conn.soundboard_emoji_input,
        )));
    }
    card_with_header(
        header,
        form.push(setting_row(
            "Name",
            row![name, add].spacing(8).align_y(Alignment::Center),
        )),
    )
}

/// The invites that can still be used, with a button making another that lasts as long as
/// `expiry_secs` (`0` = forever) and presets picking that.
fn view_invites_card<'a>(
    conn: &'a ConnectedServerState,
    invites: Option<&'a [ListedInvite]>,
    expiry_secs: u64,
) -> Element<'a, Message> {
    let new_invite = button(
        row![
            icons::icon(Icon::Plus, 13.0, theme::TEXT_PRIMARY),
            text("New Invite").size(13),
        ]
        .spacing(6)
        .align_y(Alignment::Center),
    )
    .padding([7, 14])
    .style(theme::primary_button(false))
    .on_press(Message::CreateInvitePressed);
    card_with_header(
        header_with(
            "Invites",
            "Invites that still let someone join. New Invite makes one for a Member, for 5 uses \
             within the time picked below.",
            new_invite,
        ),
        column![
            setting_row("Expires After", invite_expiry_presets(expiry_secs)),
            invite_list(conn, invites),
        ],
    )
}

/// Buttons picking how long new invites last, with `picked` (in seconds, `0` = forever)
/// highlighted.
fn invite_expiry_presets<'a>(picked: u64) -> Element<'a, Message> {
    INVITE_EXPIRY_PRESETS_SECS
        .iter()
        .fold(Row::new().spacing(6), |buttons, &secs| {
            buttons.push(
                button(text(invite_expiry_label(secs)).size(12))
                    .padding([4, 9])
                    .style(theme::toggle_button(false, picked == secs))
                    .on_press(Message::InviteExpiryPicked(secs)),
            )
        })
        .into()
}

/// An invite lifetime of `secs` seconds (`0` = forever) as its preset button shows it.
fn invite_expiry_label(secs: u64) -> String {
    const HOUR: u64 = 3600;
    const DAY: u64 = 24 * HOUR;
    match secs {
        0 => "Never".to_string(),
        s if s % DAY == 0 => match s / DAY {
            1 => "1 day".to_string(),
            d => format!("{d} days"),
        },
        s => match (s / HOUR).max(1) {
            1 => "1 hour".to_string(),
            h => format!("{h} hours"),
        },
    }
}

/// The people banned from the server.
fn view_bans_card<'a>(
    conn: &'a ConnectedServerState,
    bans: Option<&'a [BanInfo]>,
) -> Element<'a, Message> {
    card_with_header(
        header_with(
            "Bans",
            "No invite lets these people back in until their ban is lifted.",
            Space::new(),
        ),
        column![ban_list(conn, bans)],
    )
}

/// The usable invites, newest first, each with buttons copying and revoking it; `None` while
/// loading.
fn invite_list<'a>(
    conn: &'a ConnectedServerState,
    invites: Option<&'a [ListedInvite]>,
) -> Element<'a, Message> {
    let Some(invites) = invites else {
        return empty_state(None, "Loading invites…");
    };
    if invites.is_empty() {
        return empty_state(
            Some(Icon::UserPlus),
            "No invite can be used right now. New Invite makes one.",
        );
    }
    let now = now_ms();
    hairline_list(invites.iter().map(|invite| {
        let info = &invite.info;
        let code: String = info.code.chars().take(8).collect();
        let creator = match &info.created_by_user_id {
            Some(id) => format!("Created by {}", member_name(conn, id)),
            None => "Created by the server".to_string(),
        };
        let details = column![
            row![
                text(format!("{} invite", role_label(info.role)))
                    .size(BODY_SIZE)
                    .color(theme::TEXT_PRIMARY),
                text(format!("{code}…"))
                    .size(NOTE_SIZE)
                    .font(Font::MONOSPACE)
                    .color(theme::TEXT_MUTED),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
            text(format!(
                "{} · {} · {creator}",
                uses_text(info.uses, info.max_uses),
                expiry_text(info.expires_at_ms, now)
            ))
            .size(NOTE_SIZE)
            .color(theme::TEXT_MUTED),
        ]
        .spacing(2);
        row![
            details,
            Space::new().width(Length::Fill),
            button(text("Copy").size(12))
                .padding([5, 10])
                .style(theme::toggle_button(false, false))
                .on_press(Message::CopyListedInvite(invite.uri.to_string())),
            button(text("Revoke").size(12))
                .padding([5, 10])
                .style(theme::soft_danger_button)
                .on_press(Message::RevokeInvite(info.code.clone())),
        ]
        .spacing(8)
        .align_y(Alignment::Center)
        .into()
    }))
}

/// The people banned, each with a button lifting the ban; `None` while loading.
fn ban_list<'a>(
    conn: &'a ConnectedServerState,
    bans: Option<&'a [BanInfo]>,
) -> Element<'a, Message> {
    let Some(bans) = bans else {
        return empty_state(None, "Loading bans…");
    };
    if bans.is_empty() {
        return empty_state(Some(Icon::Shield), "Nobody is banned.");
    }
    hairline_list(bans.iter().map(|ban| {
        let mut name = row![
            text(&ban.display_name)
                .size(BODY_SIZE)
                .color(theme::TEXT_PRIMARY)
        ]
        .spacing(8)
        .align_y(Alignment::Center);
        if let Some(key) = short_key(&ban.public_key) {
            name = name.push(
                text(key)
                    .size(NOTE_SIZE)
                    .font(Font::MONOSPACE)
                    .color(theme::TEXT_MUTED),
            );
        }
        let by = match &ban.banned_by_user_id {
            Some(id) => format!("Banned by {}", member_name(conn, id)),
            None => "Banned".to_string(),
        };
        row![
            avatar::member_avatar(conn, &ban.user_id, &ban.display_name, LIST_AVATAR_SIZE),
            column![
                name,
                text(format!("{by} · {}", format_timestamp_ms(ban.banned_at_ms)))
                    .size(NOTE_SIZE)
                    .color(theme::TEXT_MUTED),
            ]
            .spacing(2),
            Space::new().width(Length::Fill),
            button(text("Unban").size(12))
                .padding([5, 10])
                .style(theme::toggle_button(false, false))
                .on_press(Message::Unban(ban.user_id.clone())),
        ]
        .spacing(10)
        .align_y(Alignment::Center)
        .into()
    }))
}

/// `rows` of an invite or ban list, flat on their card with hairlines between them, so a long
/// list stays compact.
fn hairline_list<'a>(rows: impl Iterator<Item = Element<'a, Message>>) -> Element<'a, Message> {
    let mut list = Column::new();
    for (index, row) in rows.enumerate() {
        if index > 0 {
            list = list.push(hairline());
        }
        // The first row starts level with the card's other content; the rest have room above
        // the hairline over them.
        list = list.push(container(row).width(Length::Fill).padding(Padding {
            top: if index == 0 { 0.0 } else { LIST_ROW_GAP },
            bottom: LIST_ROW_GAP,
            ..Padding::ZERO
        }));
    }
    list.into()
}

/// What an empty or loading list shows in its place: `note`, under a faint `icon` if any,
/// centred.
fn empty_state<'a>(icon: Option<Icon>, note: impl text::IntoFragment<'a>) -> Element<'a, Message> {
    let mut content = Column::new().spacing(10).align_x(Alignment::Center);
    if let Some(icon) = icon {
        content = content.push(icons::icon(icon, EMPTY_ICON_SIZE, theme::TEXT_HINT));
    }
    container(content.push(text(note).size(BODY_SIZE).color(theme::TEXT_MUTED)))
        .center_x(Length::Fill)
        .padding([16, 0])
        .into()
}

/// `count` members, in words.
fn member_count(count: usize) -> String {
    match count {
        1 => "1 member".to_string(),
        n => format!("{n} members"),
    }
}

/// The name of member `user_id`, or a stand-in once they are no member.
fn member_name<'a>(conn: &'a ConnectedServerState, user_id: &str) -> &'a str {
    conn.users
        .iter()
        .find(|u| u.id == user_id)
        .map_or("a former member", |u| u.display_name.as_str())
}

/// How much of an invite allowing `max_uses` uses (`0` = any number) is used.
fn uses_text(uses: u32, max_uses: u32) -> String {
    match max_uses {
        0 => format!("{uses} used, no limit"),
        1 => format!("{uses} of 1 use"),
        _ => format!("{uses} of {max_uses} uses"),
    }
}

/// When an invite expiring at `expires_at_ms` does, as seen at `now_ms`.
fn expiry_text(expires_at_ms: Option<i64>, now_ms: i64) -> String {
    const MINUTE: i64 = 60_000;
    const HOUR: i64 = 60 * MINUTE;
    const DAY: i64 = 24 * HOUR;
    let Some(at) = expires_at_ms else {
        return "never expires".to_string();
    };
    let left = at.saturating_sub(now_ms);
    if left < HOUR {
        format!("expires in {} min", (left / MINUTE).max(1))
    } else if left < 2 * DAY {
        format!("expires in {} h", left / HOUR)
    } else {
        format!("expires in {} days", left / DAY)
    }
}

/// The current time in Unix milliseconds.
fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invite_uses_and_expiry_read_naturally() {
        assert_eq!(uses_text(3, 0), "3 used, no limit");
        assert_eq!(uses_text(0, 1), "0 of 1 use");
        assert_eq!(uses_text(2, 5), "2 of 5 uses");

        let hour = 3_600_000;
        assert_eq!(expiry_text(None, 0), "never expires");
        assert_eq!(expiry_text(Some(10_000), 0), "expires in 1 min");
        assert_eq!(
            expiry_text(Some(23 * hour + 59 * 60_000), 0),
            "expires in 23 h"
        );
        assert_eq!(expiry_text(Some(47 * hour), 0), "expires in 47 h");
        assert_eq!(expiry_text(Some(7 * 24 * hour), 0), "expires in 7 days");
    }

    #[test]
    fn invite_expiry_presets_read_naturally() {
        let labels: Vec<String> = INVITE_EXPIRY_PRESETS_SECS
            .iter()
            .map(|&secs| invite_expiry_label(secs))
            .collect();
        assert_eq!(labels, ["1 hour", "1 day", "7 days", "30 days", "Never"]);
        assert_eq!(invite_expiry_label(6 * 3600), "6 hours");
    }

    #[test]
    fn member_counts_read_naturally() {
        assert_eq!(member_count(1), "1 member");
        assert_eq!(member_count(0), "0 members");
        assert_eq!(member_count(12), "12 members");
    }
}
