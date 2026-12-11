//! "Setup needed" window: explains what's blocking a feature and how to fix it.

use gtk4 as gtk;
use adw::prelude::*;

pub fn show(
    app: &gtk::Application,
    title: &str,
    text: &str,
    can_fix: bool,
    copy: Option<String>,
    on_fix: impl Fn() + 'static,
    on_recheck: Option<Box<dyn Fn()>>,
) {
    let window = gtk::Window::builder()
        .application(app)
        .title(title)
        .default_width(680)
        .default_height(520)
        .build();
    let label = gtk::Label::builder()
        .label(text)
        .wrap(true)
        .selectable(true)
        .xalign(0.0)
        .yalign(0.0)
        .margin_top(18)
        .margin_bottom(18)
        .margin_start(18)
        .margin_end(18)
        .build();
    let scroll = gtk::ScrolledWindow::builder().child(&label).vexpand(true).build();
    let buttons = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .halign(gtk::Align::End)
        .margin_start(12)
        .margin_end(12)
        .margin_bottom(12)
        .build();
    if can_fix {
        let fix = gtk::Button::with_label("Fix Firewall…");
        fix.add_css_class("suggested-action");
        let w = window.downgrade();
        fix.connect_clicked(move |_| {
            on_fix();
            if let Some(w) = w.upgrade() {
                w.close();
            }
        });
        buttons.append(&fix);
    }
    if let Some(cmd) = copy {
        let b = gtk::Button::with_label("Copy command");
        b.set_tooltip_text(Some(&cmd));
        if !can_fix {
            b.add_css_class("suggested-action");
        }
        b.connect_clicked(move |b| {
            b.clipboard().set_text(&cmd);
            b.set_label("Copied");
        });
        buttons.append(&b);
    }
    if let Some(recheck) = on_recheck {
        let b = gtk::Button::with_label("Check again");
        if !can_fix {
            b.add_css_class("suggested-action");
        }
        let w = window.downgrade();
        b.connect_clicked(move |_| {
            recheck();
            if let Some(w) = w.upgrade() {
                w.close();
            }
        });
        buttons.append(&b);
    }
    let close = gtk::Button::with_label("Close");
    let w = window.downgrade();
    close.connect_clicked(move |_| {
        if let Some(w) = w.upgrade() {
            w.close();
        }
    });
    buttons.append(&close);
    let vbox = gtk::Box::new(gtk::Orientation::Vertical, 0);
    vbox.append(&scroll);
    vbox.append(&buttons);
    window.set_child(Some(&vbox));
    window.present();
}

pub fn about(parent: Option<&gtk::Widget>) {
    // libadwaita's About dialog: one fixed-size window whose Credits and
    // Legal pages slide in, instead of GTK's, which resized on Credits.
    let about = adw::AboutDialog::builder()
        .application_name("Airway")
        .application_icon("io.github.brent_holden.Airway")
        .version(env!("CARGO_PKG_VERSION"))
        .comments("Play your desktop audio on AirPlay and Chromecast speakers, mirror your screen to an Apple TV, and play from iPads, iPhones and Android apps on this computer.")
        .developer_name("Brent Holden")
        .website("https://github.com/brent-holden/airway")
        .issue_url("https://github.com/brent-holden/airway/issues")
        .license_type(gtk::License::Gpl30)
        .copyright("© 2026 Brent Holden and Airway contributors")
        .developers(vec!["Brent Holden", "Claude (Anthropic)"])
        .build();
    about.add_credit_section(
        Some("Bundled code"),
        &[
            "playfair FairPlay SAP decryption (GPL-3.0)",
            "UxPlay FairPlay wrapper and FairPlay v2 by Juho Vähä-Herttua, F. Duncanh, Omar Roth (LGPL-2.1+) https://github.com/FDH2/UxPlay",
        ],
    );
    about.present(parent);
}

/// Small dialog to rename the receiver.
pub fn rename(app: &gtk::Application, current: &str, on_save: impl Fn(String) + 'static) {
    let window = gtk::Window::builder()
        .application(app)
        .title("Rename receiver")
        .default_width(420)
        .resizable(false)
        .build();
    let vbox = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_top(18)
        .margin_bottom(18)
        .margin_start(18)
        .margin_end(18)
        .build();
    let hint = gtk::Label::builder()
        .label("This is the name iPads and iPhones show under Screen Mirroring, and Android apps show in their list of devices.")
        .wrap(true)
        .xalign(0.0)
        .build();
    let entry = gtk::Entry::builder().text(current).activates_default(true).max_length(50).build();
    let buttons = gtk::Box::builder().orientation(gtk::Orientation::Horizontal).spacing(8).halign(gtk::Align::End).build();
    let cancel = gtk::Button::with_label("Cancel");
    let save = gtk::Button::with_label("Rename");
    save.add_css_class("suggested-action");
    buttons.append(&cancel);
    buttons.append(&save);
    vbox.append(&hint);
    vbox.append(&entry);
    vbox.append(&buttons);
    window.set_child(Some(&vbox));
    window.set_default_widget(Some(&save));
    let w = window.downgrade();
    cancel.connect_clicked(move |_| {
        if let Some(w) = w.upgrade() {
            w.close();
        }
    });
    let w = window.downgrade();
    let e = entry.clone();
    save.connect_clicked(move |_| {
        on_save(e.text().to_string());
        if let Some(w) = w.upgrade() {
            w.close();
        }
    });
    window.present();
    entry.grab_focus();
}

/// Password prompt for a password-protected AirPlay speaker.
/// `pin`: the device is another computer running Airway, which asks for the
/// receiver PIN set there rather than an AirPlay password.
pub fn password(app: &gtk::Application, label: &str, wrong: bool, pin: bool, on_ok: impl Fn(String) + 'static) {
    let what = if pin { "receiver PIN" } else { "AirPlay password" };
    let window = gtk::Window::builder()
        .application(app)
        .title(format!("{} for {label}", if pin { "Receiver PIN" } else { "AirPlay password" }))
        .default_width(420)
        .resizable(false)
        .build();
    let vbox = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_top(18)
        .margin_bottom(18)
        .margin_start(18)
        .margin_end(18)
        .build();
    let text = match (wrong, pin) {
        (true, _) => format!("That {what} was rejected by {label}. Try again:"),
        (false, true) => format!("{label} asks for its receiver PIN (set in Airway's settings on that computer). Airway will remember it."),
        (false, false) => format!("{label} is protected with an AirPlay password. Airway will remember it."),
    };
    let hint = gtk::Label::builder().label(text).wrap(true).xalign(0.0).build();
    if wrong {
        hint.add_css_class("error");
    }
    let entry = gtk::PasswordEntry::builder().show_peek_icon(true).activates_default(true).build();
    let buttons = gtk::Box::builder().orientation(gtk::Orientation::Horizontal).spacing(8).halign(gtk::Align::End).build();
    let cancel = gtk::Button::with_label("Cancel");
    let ok = gtk::Button::with_label("Connect");
    ok.add_css_class("suggested-action");
    buttons.append(&cancel);
    buttons.append(&ok);
    vbox.append(&hint);
    vbox.append(&entry);
    vbox.append(&buttons);
    window.set_child(Some(&vbox));
    window.set_default_widget(Some(&ok));
    let w = window.downgrade();
    cancel.connect_clicked(move |_| {
        if let Some(w) = w.upgrade() {
            w.close();
        }
    });
    let w = window.downgrade();
    let e = entry.clone();
    ok.connect_clicked(move |_| {
        let pw = e.text().to_string();
        if !pw.is_empty() {
            on_ok(pw);
        }
        if let Some(w) = w.upgrade() {
            w.close();
        }
    });
    window.present();
    entry.grab_focus();
}

/// PIN prompt for pairing with an Apple TV.
/// Pairing code prompt. `password`: None = the TV shows a 4-digit PIN;
/// Some(wrong) = the TV has "Require Password" on, so its AirPlay password is
/// the pairing code (tvOS shows no PIN then).
pub fn pin(app: &gtk::Application, label: &str, password: Option<bool>, on_ok: impl Fn(String) + 'static) {
    let window = gtk::Window::builder()
        .application(app)
        .title(format!("Pair with {label}"))
        .default_width(380)
        .resizable(false)
        .build();
    let vbox = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_top(18)
        .margin_bottom(18)
        .margin_start(18)
        .margin_end(18)
        .build();
    let hint = gtk::Label::builder()
        .label(match password {
            None => format!("{label} is showing a 4-digit code. Enter it to pair; you only need to do this once."),
            Some(false) => format!("{label} requires a password. Enter its AirPlay password to pair (or the code, if the TV shows one); you only need to do this once."),
            Some(true) => format!("That password didn't work. Enter the AirPlay password set on {label}."),
        })
        .wrap(true)
        .xalign(0.0)
        .build();
    let entry = if password.is_some() {
        gtk::Entry::builder().visibility(false).input_purpose(gtk::InputPurpose::Password).activates_default(true).build()
    } else {
        let e = gtk::Entry::builder().max_length(8).input_purpose(gtk::InputPurpose::Digits).activates_default(true).build();
        e.add_css_class("title-1");
        e
    };
    let buttons = gtk::Box::builder().orientation(gtk::Orientation::Horizontal).spacing(8).halign(gtk::Align::End).build();
    let cancel = gtk::Button::with_label("Cancel");
    let ok = gtk::Button::with_label("Pair");
    ok.add_css_class("suggested-action");
    buttons.append(&cancel);
    buttons.append(&ok);
    vbox.append(&hint);
    vbox.append(&entry);
    vbox.append(&buttons);
    window.set_child(Some(&vbox));
    window.set_default_widget(Some(&ok));
    let w = window.downgrade();
    cancel.connect_clicked(move |_| {
        if let Some(w) = w.upgrade() {
            w.close();
        }
    });
    let w = window.downgrade();
    let e = entry.clone();
    ok.connect_clicked(move |_| {
        let pin: String = if password.is_some() { e.text().to_string() } else { e.text().chars().filter(|c| c.is_ascii_digit()).collect() };
        if !pin.is_empty() {
            on_ok(pin);
        }
        if let Some(w) = w.upgrade() {
            w.close();
        }
    });
    window.present();
    entry.grab_focus();
}

/// Receiver PIN settings: require a PIN and choose it.
pub fn receiver_pin(app: &gtk::Application, current: Option<&str>, on_save: impl Fn(Option<String>) + 'static) {
    let window = gtk::Window::builder()
        .application(app)
        .title("Receiver PIN")
        .default_width(420)
        .resizable(false)
        .build();
    let vbox = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_top(18)
        .margin_bottom(18)
        .margin_start(18)
        .margin_end(18)
        .build();
    let row = gtk::Box::builder().orientation(gtk::Orientation::Horizontal).spacing(12).build();
    let lbl = gtk::Label::builder().label("Require a PIN to mirror to this computer").hexpand(true).xalign(0.0).build();
    let switch = gtk::Switch::builder().active(current.is_some()).valign(gtk::Align::Center).build();
    row.append(&lbl);
    row.append(&switch);
    let hint = gtk::Label::builder()
        .label("iPads and iPhones will ask for this PIN when you pick this computer under Screen Mirroring. They remember it, so it's usually asked once. Android apps can't enter a PIN, so Airway asks you on this computer before a new one plays here.")
        .wrap(true)
        .xalign(0.0)
        .build();
    hint.add_css_class("dim-label");
    let entry = gtk::Entry::builder()
        .text(current.unwrap_or(""))
        .placeholder_text("4–8 digits")
        .max_length(8)
        .input_purpose(gtk::InputPurpose::Digits)
        .activates_default(true)
        .sensitive(current.is_some())
        .build();
    entry.add_css_class("title-2");
    let error = gtk::Label::builder().xalign(0.0).build();
    error.add_css_class("error");
    let e = entry.clone();
    switch.connect_active_notify(move |s| {
        e.set_sensitive(s.is_active());
        if s.is_active() {
            e.grab_focus();
        }
    });
    let buttons = gtk::Box::builder().orientation(gtk::Orientation::Horizontal).spacing(8).halign(gtk::Align::End).build();
    let cancel = gtk::Button::with_label("Cancel");
    let save = gtk::Button::with_label("Save");
    save.add_css_class("suggested-action");
    buttons.append(&cancel);
    buttons.append(&save);
    vbox.append(&row);
    vbox.append(&hint);
    vbox.append(&entry);
    vbox.append(&error);
    vbox.append(&buttons);
    window.set_child(Some(&vbox));
    window.set_default_widget(Some(&save));
    let w = window.downgrade();
    cancel.connect_clicked(move |_| {
        if let Some(w) = w.upgrade() {
            w.close();
        }
    });
    let (w, e, sw, err) = (window.downgrade(), entry.clone(), switch.clone(), error.clone());
    save.connect_clicked(move |_| {
        if !sw.is_active() {
            on_save(None);
        } else {
            let pin = e.text().to_string();
            if pin.len() < 4 || !pin.chars().all(|c| c.is_ascii_digit()) {
                err.set_label("Use 4 to 8 digits.");
                return;
            }
            on_save(Some(pin));
        }
        if let Some(w) = w.upgrade() {
            w.close();
        }
    });
    window.present();
}

/// "Allow this device?" when notifications aren't available. `on_decide`
/// gets Some(always) for Allow / Always allow, None for Deny (also when the
/// window is closed or the sender gives up waiting).
pub fn allow_device(app: &gtk::Application, name: &str, detail: &str, on_decide: impl Fn(Option<bool>) + 'static) {
    let window = gtk::Window::builder()
        .application(app)
        .title("Allow this device?")
        .default_width(420)
        .resizable(false)
        .build();
    let vbox = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_top(18)
        .margin_bottom(18)
        .margin_start(18)
        .margin_end(18)
        .build();
    let title = gtk::Label::builder().label(format!("{name} wants to play on this computer")).wrap(true).xalign(0.0).build();
    title.add_css_class("title-4");
    let hint = gtk::Label::builder().label(detail).wrap(true).xalign(0.0).build();
    hint.add_css_class("dim-label");
    let buttons = gtk::Box::builder().orientation(gtk::Orientation::Horizontal).spacing(8).halign(gtk::Align::End).build();
    let deny = gtk::Button::with_label("Deny");
    let once = gtk::Button::with_label("Allow");
    let always = gtk::Button::with_label("Always allow");
    always.add_css_class("suggested-action");
    for b in [&deny, &once, &always] {
        buttons.append(b);
    }
    vbox.append(&title);
    vbox.append(&hint);
    vbox.append(&buttons);
    window.set_child(Some(&vbox));
    let decide = std::rc::Rc::new(std::cell::RefCell::new(Some(Box::new(on_decide) as Box<dyn Fn(Option<bool>)>)));
    let answer = {
        let decide = decide.clone();
        let w = window.downgrade();
        move |d: Option<bool>| {
            let f = decide.borrow_mut().take();
            if let Some(f) = f {
                f(d);
                if let Some(w) = w.upgrade() {
                    w.close();
                }
            }
        }
    };
    let a = answer.clone();
    deny.connect_clicked(move |_| a(None));
    let a = answer.clone();
    once.connect_clicked(move |_| a(Some(false)));
    let a = answer.clone();
    always.connect_clicked(move |_| a(Some(true)));
    let d = decide.clone();
    window.connect_close_request(move |_| {
        let f = d.borrow_mut().take();
        if let Some(f) = f {
            f(None);
        }
        gtk::glib::Propagation::Proceed
    });
    // The sender stops waiting after this; so does the question.
    let a = answer;
    gtk::glib::timeout_add_seconds_local_once(crate::receiver::access::ASK_TIMEOUT.as_secs() as u32, move || a(None));
    window.present();
}
