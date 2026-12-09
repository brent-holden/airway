//! "Setup needed" window: explains what's blocking a feature and how to fix it.

use gtk4 as gtk;
use gtk4::prelude::*;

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
        let fix = gtk::Button::with_label("Fix firewall…");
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

pub fn about(app: &gtk::Application) {
    let about = gtk::AboutDialog::builder()
        .program_name("Airway")
        .version(env!("CARGO_PKG_VERSION"))
        .comments("Send desktop audio to AirPlay and Chromecast speakers, and mirror an iPad or iPhone to this computer.")
        .logo_icon_name("io.github.airway.Airway")
        .website("https://github.com/brent-holden/airway")
        .website_label("github.com/brent-holden/airway")
        .license_type(gtk::License::Gpl30)
        .copyright("© 2026 Brent Holden and Airway contributors")
        .authors(vec!["Brent Holden".to_string(), "Claude (Anthropic)".to_string()])
        .build();
    about.add_credit_section(
        "Bundled code",
        &[
            "playfair FairPlay SAP decryption (GPL-3.0)",
            "UxPlay FairPlay wrapper and FairPlay v2 by Juho Vähä-Herttua, F. Duncanh, Omar Roth (LGPL-2.1+) https://github.com/FDH2/UxPlay",
        ],
    );
    about.set_application(Some(app));
    about.present();
}
