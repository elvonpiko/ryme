//! The real card, driven by clicks and keys through Slint's testing backend.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use i_slint_backend_testing::{init_no_event_loop, mock_elapsed_time, ElementHandle};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, ModelRc, PhysicalSize, SharedString, VecModel};

use crate::{Channel, MainWindow};

/// One backend for each test thread.
pub(crate) fn ready() {
    thread_local! {
        static READY: () = init_no_event_loop();
    }
    READY.with(|_| {});
}

struct Card {
    ui: MainWindow,
    sent: Rc<RefCell<Vec<String>>>,
    talk: Rc<RefCell<Vec<bool>>>,
    typing: Rc<RefCell<Vec<bool>>>,
}

impl Card {
    /// The home page of a room, as it is right after joining.
    fn in_a_room() -> Self {
        let card = Self::outside();
        card.ui.set_joined(0);
        card.settle();
        card
    }

    /// On the server, and not in a room yet.
    fn outside() -> Self {
        ready();
        let ui = MainWindow::new().expect("the card");
        let sent = Rc::new(RefCell::new(Vec::new()));
        let talk = Rc::new(RefCell::new(Vec::new()));
        let typing = Rc::new(RefCell::new(Vec::new()));
        ui.on_send_chat({
            let sent = sent.clone();
            move |line| {
                sent.borrow_mut().push(line.to_string());
                true
            }
        });
        ui.on_v_key({
            let talk = talk.clone();
            move |down| talk.borrow_mut().push(down)
        });
        ui.on_set_typing({
            let typing = typing.clone();
            move |on| typing.borrow_mut().push(on)
        });
        ui.set_channels(ModelRc::new(VecModel::from(vec![Channel {
            name: "Lobby".into(),
            count: 1,
        }])));
        ui.set_ptt(true);
        ui.show().expect("show the card");
        ui.window().set_size(PhysicalSize::new(384, 290));
        ui.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        let card = Self {
            ui,
            sent,
            talk,
            typing,
        };
        card.settle();
        card.ui.set_inside(true);
        card.settle();
        card
    }

    /// Let bindings, page slides and focus changes finish.
    fn settle(&self) {
        for _ in 0..4 {
            mock_elapsed_time(Duration::from_millis(100));
        }
    }

    fn find(&self, label: &str) -> Option<ElementHandle> {
        ElementHandle::find_by_accessible_label(&self.ui, label).next()
    }

    fn click(&self, label: &str) {
        let target = self
            .find(label)
            .unwrap_or_else(|| panic!("no {label} on the card"));
        let (at, size) = (target.absolute_position(), target.size());
        let position = LogicalPosition::new(at.x + size.width / 2.0, at.y + size.height / 2.0);
        let button = PointerEventButton::Left;
        let window = self.ui.window();
        window.dispatch_event(WindowEvent::PointerMoved { position });
        window.dispatch_event(WindowEvent::PointerPressed { position, button });
        window.dispatch_event(WindowEvent::PointerReleased { position, button });
        self.settle();
    }

    fn press(&self, key: impl Into<SharedString>) {
        let text = key.into();
        let window = self.ui.window();
        window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        window.dispatch_event(WindowEvent::KeyReleased { text });
        self.settle();
    }

    fn write(&self, line: &str) {
        for letter in line.chars() {
            self.press(letter);
        }
    }

    fn sent(&self) -> Vec<String> {
        self.sent.borrow().clone()
    }

    /// True when holding the talk key opens the microphone, and letting go shuts it.
    fn talk_key_works(&self) -> bool {
        self.talk.borrow_mut().clear();
        self.press("v");
        *self.talk.borrow() == [true, false]
    }

    fn box_of(&self, label: &str) -> (f32, f32, f32, f32) {
        let target = self
            .find(label)
            .unwrap_or_else(|| panic!("no {label} on the card"));
        let at = target.absolute_position();
        let size = target.size();
        (at.x, at.y, size.width, size.height)
    }
}

fn overlaps(a: (f32, f32, f32, f32), b: (f32, f32, f32, f32)) -> bool {
    a.0 < b.0 + b.2 && a.0 + a.2 > b.0 && a.1 < b.1 + b.3 && a.1 + a.3 > b.1
}

fn on_the_card(box_: (f32, f32, f32, f32)) -> bool {
    box_.0 >= 0.0 && box_.1 >= 0.0 && box_.0 + box_.2 <= 384.0 && box_.1 + box_.3 <= 290.0
}

#[test]
fn chat_opens_ready_to_type_and_stays_ready() {
    let card = Card::in_a_room();
    card.click("Chat");
    assert_eq!(card.ui.get_panel(), 2);
    card.write("over here");
    assert_eq!(card.ui.get_draft(), "over here");
    card.press(Key::Return);
    assert_eq!(card.sent(), ["over here"]);
    assert_eq!(card.ui.get_draft(), "");
    // No click in between.
    card.write("and again");
    card.press(Key::Return);
    assert_eq!(card.sent(), ["over here", "and again"]);
    // The page is made new each time it opens.
    card.click("Back");
    card.click("Chat");
    card.write("third");
    card.press(Key::Return);
    assert_eq!(card.sent().last().unwrap(), "third");
}

#[test]
fn a_refused_line_stays_in_the_field() {
    let card = Card::in_a_room();
    card.ui.on_send_chat(|_| false);
    card.click("Chat");
    card.write("too long");
    card.press(Key::Return);
    assert_eq!(card.ui.get_draft(), "too long");
}

#[test]
fn escape_leaves_the_chat_and_the_talk_key_works_again() {
    let card = Card::in_a_room();
    assert!(card.talk_key_works());
    card.click("Chat");
    card.write("half a li");
    card.press(Key::Escape);
    assert_eq!(card.ui.get_panel(), 0);
    assert!(card.talk_key_works());
    assert_eq!(card.ui.get_draft(), "half a li");
    card.click("Chat");
    card.click("Back");
    assert_eq!(card.ui.get_panel(), 0);
    assert!(card.talk_key_works());
}

#[test]
fn the_talk_key_is_only_a_letter_in_chat() {
    let card = Card::in_a_room();
    card.click("Chat");
    card.talk.borrow_mut().clear();
    card.write("vV very vivid");
    card.press(Key::Tab);
    card.press("v");
    assert!(
        !card.talk.borrow().contains(&true),
        "typing opened the microphone"
    );
    assert_eq!(card.ui.get_draft(), "vV very vividv");
    // The audio thread can see the keyboard without the window, so it is told.
    assert_eq!(*card.typing.borrow(), [true]);
    card.ui
        .window()
        .dispatch_event(WindowEvent::WindowActiveChanged(false));
    card.settle();
    assert_eq!(*card.typing.borrow(), [true, false]);
    card.ui
        .window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    card.settle();
    assert_eq!(*card.typing.borrow(), [true, false, true]);
    card.press(Key::Escape);
    assert_eq!(*card.typing.borrow(), [true, false, true, false]);
}

#[test]
fn escape_answers_the_question_before_it_leaves_the_page() {
    let card = Card::in_a_room();
    let weak = card.ui.as_weak();
    card.ui
        .on_confirm_no(move || weak.unwrap().set_confirming(false));
    card.click("Chat");
    card.ui.set_confirming(true);
    card.settle();
    card.press(Key::Escape);
    assert!(!card.ui.get_confirming());
    assert_eq!(card.ui.get_panel(), 2);
    card.press(Key::Escape);
    assert_eq!(card.ui.get_panel(), 0);
}

#[test]
fn tab_does_not_reach_the_join_page_under_a_room() {
    let card = Card::in_a_room();
    card.ui.set_display_name("Mara".into());
    card.press(Key::Tab);
    assert!(card.talk_key_works());
    assert_eq!(card.ui.get_display_name(), "Mara");
}

#[test]
fn a_device_is_picked_by_name() {
    let card = Card::in_a_room();
    let asked = Rc::new(RefCell::new(Vec::new()));
    let picked = Rc::new(RefCell::new(Vec::new()));
    card.ui.on_list_devices({
        let asked = asked.clone();
        move |which| asked.borrow_mut().push(which)
    });
    card.ui.on_pick_device({
        let picked = picked.clone();
        move |at| picked.borrow_mut().push(at)
    });
    card.click("Settings");
    card.click("Microphone");
    assert_eq!(*asked.borrow(), [1]);
    card.ui.set_devices(ModelRc::new(VecModel::from(vec![
        SharedString::from("Default"),
        SharedString::from("USB Mic"),
    ])));
    card.ui.set_device_list(1);
    card.settle();
    card.click("USB Mic");
    assert_eq!(*picked.borrow(), [1]);
    // Escape closes the list, then the page.
    card.press(Key::Escape);
    assert_eq!((card.ui.get_device_list(), card.ui.get_panel()), (0, 3));
    card.press(Key::Escape);
    assert_eq!(card.ui.get_panel(), 0);
}

#[test]
fn a_talk_key_prompt_does_not_outlive_the_settings_page() {
    let card = Card::in_a_room();
    card.click("Settings");
    card.ui.set_capture_key(true);
    card.click("Back");
    assert!(!card.ui.get_capture_key());
    assert!(card.talk_key_works());
}

#[test]
fn settings_footer_stays_below_the_list() {
    let card = Card::in_a_room();
    card.ui.set_display_name("Jonas".into());
    card.ui.set_input_name("Studio USB Mic".into());
    card.ui.set_output_name("Headphones".into());
    card.ui.set_ping_on(true);
    card.ui.set_ping_text("14 ms · QUIC".into());
    card.click("Settings");
    let speakers = card.box_of("Speakers");
    let update = card.box_of("Check for update");
    let logout = card.box_of("Log out");
    let forget = card.box_of("Forget this server");
    let quit = card.box_of("Quit Ryme");
    // The row can sit against the footer clip. A covered row would put the
    // buttons through the middle of Speakers, not a pixel past its edge.
    assert!(
        speakers.1 + speakers.3 <= update.1 + 2.0,
        "settings list ran into the footer"
    );
    assert!(
        !overlaps(
            (speakers.0, speakers.1, speakers.2, speakers.3 / 2.0),
            update
        ) && !overlaps(
            (speakers.0, speakers.1, speakers.2, speakers.3 / 2.0),
            logout
        ),
        "settings list ran into the footer"
    );
    assert!(on_the_card(update) && on_the_card(logout));
    assert!(on_the_card(forget) && on_the_card(quit));
}

#[test]
fn a_full_chat_keeps_the_field_on_the_card() {
    let card = Card::in_a_room();
    let lines: Vec<crate::Line> = (0..12)
        .map(|i| crate::Line {
            author: "Mina".into(),
            body: format!("Line {i} stays inside the card.").into(),
            mine: i % 2 == 0,
            link: "".into(),
        })
        .collect();
    card.ui.set_lines(ModelRc::new(VecModel::from(lines)));
    card.click("Chat");
    let field = card.box_of("Say something");
    let last = card.box_of("Line 11 stays inside the card.");
    assert!(on_the_card(field), "the chat field left the card");
    assert!(
        last.1 + last.3 <= field.1,
        "the last line ran into the field"
    );

    let card = Card::in_a_room();
    card.click("Chat");
    let lines: Vec<crate::Line> = (0..12)
        .map(|i| crate::Line {
            author: "Mina".into(),
            body: format!("Later line {i} stays inside the card.").into(),
            mine: i % 2 == 0,
            link: "".into(),
        })
        .collect();
    card.ui.set_lines(ModelRc::new(VecModel::from(lines)));
    card.settle();
    let field = card.box_of("Say something");
    let last = card.box_of("Later line 11 stays inside the card.");
    assert!(on_the_card(field), "the chat field left the card");
    assert!(
        last.1 + last.3 <= field.1,
        "a line that arrived later ran into the field"
    );
}

#[test]
fn chat_and_leave_are_there_only_in_a_room() {
    let card = Card::outside();
    assert!(card.find("Mute").is_some());
    assert!(card.find("Chat").is_none());
    assert!(card.find("Leave").is_none());
    card.ui.set_joined(0);
    card.settle();
    assert!(card.find("Chat").is_some());
    assert!(card.find("Leave").is_some());
}
