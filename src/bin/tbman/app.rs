// Thunderbolt/USB4 live device manager
//
// Copyright (C) 2023, Intel Corporation
// Author: Mika Westerberg <mika.westerberg@linux.intel.com>

use crate::{
    theme,
    views::{AdapterView, FitView, NumberEditView},
};
use cursive::{
    Cursive, View, With,
    align::HAlign,
    direction::Orientation,
    event::{Callback, Event, EventResult, EventTrigger, Key},
    theme::Style,
    utils::span::SpannedString,
    view::{Finder, Nameable, Resizable},
    views::{
        Canvas, Checkbox, Dialog, DialogFocus, DummyView, EditView, HideableView, Layer,
        LinearLayout, ListView, NamedView, OnEventView, Panel, ScrollView, SelectView, TextView,
        ThemedView,
    },
};
use nix::sys::time::{TimeVal, TimeValLike};
use std::{
    collections::{BTreeSet, HashMap},
    fs::{self, File},
    io::{self, BufWriter, Write},
    path::Path,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};
use tbtools::{
    Address, Device, Kind, Pdf, Version,
    debugfs::{Adapter, BitField, BitFields, Name, PathEntry, Register, Type},
    drom::{DromEntry, RankType, SingleDataPathPreference, TmuMode, TmuRate},
    kmsg::{self, Message},
    monitor::{self, ChangeEvent},
    operation::Operations,
    sideband::{self, Opcode, Sideband, SidebandRegister},
    state::{self as saved, CaptureOptions},
    trace::{
        self, Analysis, Entry, HtmlInfo, HtmlPage, OtherEntry, Record, Registers, RingEntry,
        RingEvent, RouterOperation, RouterOperationDecoder, SidebandAccess, SidebandDecoder,
    },
    tree::{self, Tree},
    tunnel::{self, Details, Tunnel},
    util, vendor, {self, ConfigSpace},
};

struct Command<'a> {
    key: &'a str,
    desc: &'a str,
    help: &'a str,
    menu: bool,
}

// Names that are part of the view hierarchy and can be found.
const DEVICES: &str = "main.devices";
const DETAILS: &str = "main.details";
const FOOTER: &str = "main.footer";

const DIALOG_NO_DEVICES: &str = "dialog.no_devices";
const DIALOG_READING: &str = "dialog.reading";
const DIALOG_READING_TUNNELS: &str = "dialog.reading_tunnels";
const DIALOG_SAVING: &str = "dialog.saving";
const DIALOG_ADAPTERS: &str = "dialog.adapters";
const DIALOG_PATHS: &str = "dialog.paths";
const DIALOG_TUNNELS: &str = "dialog.tunnels";
const DIALOG_REGISTERS: &str = "dialog.registers";
const DIALOG_TMU: &str = "dialog.tmu";
const DIALOG_TRACE: &str = "dialog.trace";
const DIALOG_DROM: &str = "dialog.drom";
const DIALOG_EVENTS: &str = "dialog.events";

const VIEW_ADAPTERS: &str = "view.adapters";
const VIEW_PATHS: &str = "view.paths";
const VIEW_TUNNELS: &str = "view.tunnels";
const VIEW_TUNNELS_STATUS: &str = "view.tunnels.status";
const VIEW_REGISTERS: &str = "view.registers";
const VIEW_REGISTERS_HEX_EDIT: &str = "view.registers.hex_edit";
const VIEW_REGISTERS_BIN_EDIT: &str = "view.registers.bin_edit";
const VIEW_REGISTERS_FIELDS: &str = "view.registers.fields";
const VIEW_REGISTERS_DIALOG: &str = "view.registers.dialog";
const VIEW_TMU: &str = "view.tmu";
const VIEW_TRACE: &str = "view.trace";
const VIEW_ENTRIES: &str = "view.entries";
const VIEW_EVENTS: &str = "view.events";
const VIEW_FILTER_LOG: &str = "view.filter.log";
const VIEW_FILTER_CONTROL: &str = "view.filter.control";
const VIEW_FILTER_RING: &str = "view.filter.ring";
const VIEW_FILTER_OTHER: &str = "view.filter.other";
const VIEW_FILTER_PROBLEMS: &str = "view.filter.problems";
const VIEW_FILTER_SIDEBAND: &str = "view.filter.sideband";
const VIEW_FILTER_OPERATIONS: &str = "view.filter.operations";
const VIEW_FILTER_DOMAIN: &str = "view.filter.domain";
const VIEW_FILTER_ROUTE: &str = "view.filter.route";

// The footer has an indicator next to this command when tracing is enabled.
const TRACE: &str = "Trace";

// This is available for a saved state if it has the trace or the kernel log.
const ENTRIES: &str = "Entries";

// These need the hardware so they are not available if viewing a saved state.
const LIVE_COMMANDS: [&str; 6] = ["Auth", TRACE, "Refresh", "Clear", "Events", "Export"];

const MAIN_COMMANDS: [Command; 19] = [
    Command {
        key: "q/ESC",
        desc: "Quit",
        help: "Exit the program or close a dialog",
        menu: true,
    },
    Command {
        key: "↑/k",
        desc: "Up",
        help: "Move up one device",
        menu: false,
    },
    Command {
        key: "↓/j",
        desc: "Down",
        help: "Move down one device",
        menu: false,
    },
    Command {
        key: "^F/^B",
        desc: "Page",
        help: "Move one page down or up, works in all lists",
        menu: false,
    },
    Command {
        key: "^D/^U",
        desc: "Half page",
        help: "Move half a page down or up, works in all lists",
        menu: false,
    },
    Command {
        key: "g/G",
        desc: "First/last",
        help: "Move to the first or last item, works in all lists",
        menu: false,
    },
    Command {
        key: "F1",
        desc: "Help",
        help: "Show this help dialog",
        menu: true,
    },
    Command {
        key: "F2",
        desc: "Auth",
        help: "Authorize or deauthorize device",
        menu: true,
    },
    Command {
        key: "F3",
        desc: TRACE,
        help: "Enables and disables kernel driver tracing",
        menu: true,
    },
    Command {
        key: "F4",
        desc: ENTRIES,
        help: "View kernel driver trace entries",
        menu: true,
    },
    Command {
        key: "F5",
        desc: "Refresh",
        help: "Refresh screen or dialog",
        menu: true,
    },
    Command {
        key: "F6",
        desc: "Adapters",
        help: "Show device adapters",
        menu: true,
    },
    Command {
        key: "F7",
        desc: "Paths",
        help: "Show paths through device",
        menu: true,
    },
    Command {
        key: "F8",
        desc: "Regs",
        help: "Access device config spaces, or sideband of a retimer",
        menu: true,
    },
    Command {
        key: "F9",
        desc: "TMU",
        help: "TMU configuration",
        menu: true,
    },
    Command {
        key: "F10",
        desc: "DROM",
        help: "Show device DROM",
        menu: true,
    },
    Command {
        key: "F11",
        desc: "Events",
        help: "Show device and tunneling events",
        menu: true,
    },
    Command {
        key: "F12",
        desc: "Tunnels",
        help: "Show tunnels of all domains",
        menu: true,
    },
    Command {
        key: "e",
        desc: "Export",
        help: "Save state of all devices to a file",
        menu: true,
    },
];

/// State that is viewed instead of this system.
struct Saved {
    state: saved::State,
    file_name: String,
    description: String,
}

static SAVED: OnceLock<Saved> = OnceLock::new();

/// Views `state` that was read from `path` instead of this system. Call before [`run()`].
pub fn set_saved(path: &Path, state: saved::State) {
    let name = path.file_name().unwrap_or(path.as_os_str());
    let mut description = format!(
        "SAVED STATE {} · kernel {}",
        name.to_string_lossy(),
        state.kernel()
    );
    if let Ok(time) = util::format_local_time(state.time()) {
        description.push_str(&format!(" · {time}"));
    }

    let _ = SAVED.set(Saved {
        state,
        file_name: name.to_string_lossy().into_owned(),
        description: printable(&description),
    });
}

fn saved() -> Option<&'static Saved> {
    SAVED.get()
}

fn has_entries(state: &saved::State) -> bool {
    state.trace().is_some() || state.dmesg().is_some()
}

fn is_available(command: &Command) -> bool {
    match saved() {
        Some(saved) if command.desc == ENTRIES => has_entries(&saved.state),
        Some(_) => !LIVE_COMMANDS.contains(&command.desc),
        None => true,
    }
}

/// Contents of the trace view. The list only has indexes to the records.
#[derive(Default)]
struct Trace {
    records: Vec<Record>,
    // Number of entries in the buffer and how many were written to it.
    written: Option<(u64, u64)>,
    analysis: Analysis,
    // Sideband accesses and router operations.
    accesses: Vec<TraceAccess>,
    // Index of the access for each record that is part of one.
    access_index: HashMap<usize, usize>,
    // Register names of each record in lower case, filled in when searching the first time.
    names: OnceLock<Vec<String>>,
}

impl Trace {
    fn access(&self, index: usize) -> Option<&TraceAccess> {
        self.accesses.get(*self.access_index.get(&index)?)
    }

    /// Returns the access that ends in this record.
    fn access_end(&self, index: usize) -> Option<&TraceAccess> {
        self.access(index)
            .filter(|access| access.records.last() == Some(&index))
    }

    fn is_problem(&self, index: usize) -> bool {
        self.analysis.problem(index).is_some()
            || self
                .access_end(index)
                .is_some_and(|access| access.is_problem)
    }
}

/// Sideband register access or router operation, and the records it consists of.
struct TraceAccess {
    records: Vec<usize>,
    is_operation: bool,
    is_poll: bool,
    is_problem: bool,
    description: String,
    fields: Vec<TraceAccessField>,
}

struct TraceAccessField {
    bits: Option<(u8, u8)>,
    value: String,
    name: String,
    value_name: Option<String>,
}

impl TraceAccess {
    fn from_sideband(access: &SidebandAccess, operations: &Operations, packets: &[usize]) -> Self {
        let description = access.describe(operations);

        Self {
            records: access.packets().iter().map(|p| packets[*p]).collect(),
            is_operation: false,
            is_poll: access.is_poll(),
            is_problem: description.is_problem,
            description: description.to_string(),
            fields: description
                .fields
                .into_iter()
                .map(|f| TraceAccessField {
                    bits: f.bits,
                    value: f.format_value(),
                    name: f.name,
                    value_name: f.value_name,
                })
                .collect(),
        }
    }

    fn from_operation(operation: &RouterOperation, packets: &[usize]) -> Self {
        let description = operation.describe();

        Self {
            records: operation.packets().iter().map(|p| packets[*p]).collect(),
            is_operation: true,
            is_poll: false,
            is_problem: description.is_problem,
            description: description.to_string(),
            fields: description
                .fields
                .into_iter()
                .map(|f| TraceAccessField {
                    bits: None,
                    value: f.value,
                    name: f.name,
                    value_name: f.value_name,
                })
                .collect(),
        }
    }
}

/// Domain number and route string.
type Route = (u32, u64);

/// What is shown in the trace view.
#[derive(Clone, PartialEq)]
struct TraceFilter {
    log: bool,
    control: bool,
    ring: bool,
    other: bool,
    problems: bool,
    sideband: bool,
    operations: bool,
    domain: Option<u32>,
    route: Option<Route>,
}

impl Default for TraceFilter {
    fn default() -> Self {
        Self {
            log: true,
            control: true,
            ring: true,
            other: true,
            problems: false,
            sideband: false,
            operations: false,
            domain: None,
            route: None,
        }
    }
}

impl TraceFilter {
    fn is_domain(&self, domain: u32) -> bool {
        self.domain.is_none_or(|d| d == domain)
    }

    fn is_access(&self, trace: &Trace, index: usize) -> bool {
        if !self.sideband && !self.operations {
            return true;
        }
        trace.access_end(index).is_some_and(|access| {
            if access.is_operation {
                self.operations
            } else {
                // The ones that only wait for a port operation to complete are not interesting.
                self.sideband && !access.is_poll
            }
        })
    }

    fn matches(&self, trace: &Trace, index: usize) -> bool {
        if self.problems && !trace.is_problem(index) {
            return false;
        }

        match &trace.records[index] {
            Record::Control(entry) => {
                self.control
                    && self.is_access(trace, index)
                    && self.is_domain(entry.domain_index())
                    && self
                        .route
                        .is_none_or(|route| route == (entry.domain_index(), entry.route()))
            }
            Record::Ring(entry) => self.ring && self.is_domain(entry.domain_index()),
            Record::Other(_) => self.other,
            Record::Log(_) => self.log,
        }
    }
}

#[derive(Default)]
struct TraceState {
    trace: Arc<Trace>,
    filter: TraceFilter,
    search: String,
}

/// Reading the tunnels takes several seconds so it is done in a separate thread.
#[derive(Default)]
struct TunnelState {
    reading: bool,
    // Something changed while reading so what we get may be stale already.
    again: bool,
}

#[derive(Default)]
struct State {
    trace: TraceState,
    tunnels: TunnelState,
}

/// Single row in the tunnel view.
struct TunnelEntry {
    kind: tunnel::Type,
    bidirectional: bool,
    // Index to the devices and the adapter number.
    src: (usize, u8),
    dst: (usize, u8),
    // Name of the host in the other end if this is host-to-host tunnel.
    remote: Option<String>,
    details: Result<Option<Details>, String>,
    hops: Vec<TunnelHop>,
    devices: Arc<Vec<Device>>,
}

struct TunnelHop {
    // Name of the path if this is the first hop of it.
    path: Option<String>,
    device: usize,
    entry: PathEntry,
}

/// List where the selection can be moved.
trait SelectList: View {
    fn up(&mut self, n: usize) -> Callback;
    fn down(&mut self, n: usize) -> Callback;
    fn first(&mut self) -> Callback;
    fn last(&mut self) -> Callback;
}

impl<T: Send + Sync + 'static> SelectList for SelectView<T> {
    fn up(&mut self, n: usize) -> Callback {
        self.select_up(n)
    }

    fn down(&mut self, n: usize) -> Callback {
        self.select_down(n)
    }

    fn first(&mut self) -> Callback {
        self.set_selection(0)
    }

    fn last(&mut self) -> Callback {
        self.set_selection(self.len().saturating_sub(1))
    }
}

impl<T: Send + Sync + 'static> SelectList for NamedView<SelectView<T>> {
    fn up(&mut self, n: usize) -> Callback {
        self.get_mut().up(n)
    }

    fn down(&mut self, n: usize) -> Callback {
        self.get_mut().down(n)
    }

    fn first(&mut self) -> Callback {
        self.get_mut().first()
    }

    fn last(&mut self) -> Callback {
        self.get_mut().last()
    }
}

/// Makes the list scrollable and to understand the vi movement keys.
fn scroll_list<V: SelectList>(list: V) -> OnEventView<ScrollView<V>> {
    fn moved<V: SelectList>(
        list: &mut ScrollView<V>,
        select: impl Fn(&mut V, usize) -> Callback,
    ) -> Option<EventResult> {
        let page = list.content_viewport().height().max(1);
        let cb = select(list.get_inner_mut(), page);
        let scrolled = list.scroll_to_important_area();
        Some(EventResult::Consumed(Some(cb)).and(scrolled))
    }

    OnEventView::new(ScrollView::new(list))
        .on_pre_event_inner('k', |l, _| moved(l, |l, _| l.up(1)))
        .on_pre_event_inner('j', |l, _| moved(l, |l, _| l.down(1)))
        .on_pre_event_inner(Event::CtrlChar('b'), |l, _| moved(l, |l, page| l.up(page)))
        .on_pre_event_inner(Event::CtrlChar('f'), |l, _| {
            moved(l, |l, page| l.down(page))
        })
        .on_pre_event_inner(Event::CtrlChar('u'), |l, _| {
            moved(l, |l, page| l.up(page.div_ceil(2)))
        })
        .on_pre_event_inner(Event::CtrlChar('d'), |l, _| {
            moved(l, |l, page| l.down(page.div_ceil(2)))
        })
        .on_pre_event_inner('g', |l, _| moved(l, |l, _| l.first()))
        .on_pre_event_inner('G', |l, _| moved(l, |l, _| l.last()))
}

/// Makes the view scrollable. The dialog should have [`scroll_keys()`] for the rest of the keys.
fn scroll_view<V: View>(view: V) -> OnEventView<ScrollView<V>> {
    fn half_page<V: View>(view: &mut ScrollView<V>, down: bool) -> Option<EventResult> {
        let viewport = view.content_viewport();
        let half = viewport.height().div_ceil(2);
        let top = if down {
            viewport.top() + half
        } else {
            viewport.top().saturating_sub(half)
        };
        Some(EventResult::consumed().and(view.set_offset((viewport.left(), top))))
    }

    OnEventView::new(ScrollView::new(view))
        .on_event_inner(Event::CtrlChar('u'), |v, _| half_page(v, false))
        .on_event_inner(Event::CtrlChar('d'), |v, _| half_page(v, true))
}

/// Same movement keys as in [`scroll_list()`] but for dialogs that have something else to scroll.
fn scroll_keys<V: View>(mut view: OnEventView<V>) -> OnEventView<V> {
    let keys = [
        (Event::Char('k'), Key::Up),
        (Event::Char('j'), Key::Down),
        (Event::CtrlChar('b'), Key::PageUp),
        (Event::CtrlChar('f'), Key::PageDown),
        (Event::Char('g'), Key::Home),
        (Event::Char('G'), Key::End),
    ];

    for (event, key) in keys {
        view.set_on_event(event, move |s| s.on_event(Event::Key(key)));
    }

    view
}

fn state(siv: &mut Cursive) -> &mut State {
    if siv.user_data::<State>().is_none() {
        siv.set_user_data(State::default());
    }
    siv.user_data().unwrap()
}

/// Lays out the commands in one row, or in two if there are too many of them to fit in 80 columns.
fn footer_rows<'a, 'b>(commands: &'b [Command<'a>]) -> Vec<Vec<Option<&'b Command<'a>>>> {
    const MAX_COMMANDS: usize = 8;
    const MAX_COLUMNS: usize = 7;

    let mut first: Vec<_> = commands
        .iter()
        .filter(|c| c.menu && is_available(c))
        .map(Some)
        .collect();
    if first.len() <= MAX_COMMANDS {
        return vec![first];
    }

    // Keep the first column only for closing the view, unless the rest do not fit.
    let last = if first.len() >= 2 * MAX_COLUMNS {
        first.pop()
    } else {
        None
    };
    let mut second = vec![last.flatten()];
    second.extend(first.split_off(1 + first.len() / 2));
    second.resize(first.len(), None);

    vec![first, second]
}

/// Returns number of rows below the dialogs.
fn footer_height(commands: &[Command]) -> usize {
    footer_rows(commands).len() + usize::from(saved().is_some())
}

fn set_footer(siv: &mut Cursive, commands: &[Command]) {
    let rows = footer_rows(commands);
    let width = |column: usize, min: usize, text: fn(&Command) -> usize| {
        rows.iter()
            .filter_map(|row| row[column])
            .map(text)
            .fold(min, usize::max)
    };
    let mut footer = SpannedString::new();

    for (i, row) in rows.iter().enumerate() {
        if i > 0 {
            footer.append("\n");
        }

        for (column, command) in row.iter().enumerate() {
            let key = width(column, 3, |c| c.key.chars().count());
            // Reserve space for the indicator so that nothing moves when tracing is toggled.
            let desc = width(column, 5, |c| {
                c.desc.chars().count() + if c.desc == TRACE { 2 } else { 0 }
            });

            if let Some(command) = command {
                footer.append_styled(format!("{:>key$}", command.key), theme::footer_key());
                if command.desc == TRACE && trace::enabled() {
                    footer.append_styled(format!("{} ", command.desc), theme::footer_desc());
                    footer.append_styled("●", theme::footer_indicator());
                    let pad = desc - command.desc.chars().count() - 1;
                    footer.append_styled(" ".repeat(pad), theme::footer_desc());
                } else {
                    footer.append_styled(format!("{:<desc$} ", command.desc), theme::footer_desc());
                }
            } else {
                footer.append_styled(" ".repeat(key + desc + 1), theme::footer_key());
            }
        }
    }

    siv.call_on_name(FOOTER, |tv: &mut TextView| {
        tv.set_content(footer);
    });
}

fn build_help(siv: &mut Cursive, about: &str, commands: &[Command]) {
    let mut help = SpannedString::new();

    for command in commands.iter().filter(|c| is_available(c)) {
        help.append_styled(format!("{:<8} ", command.key), theme::dialog_label());
        help.append(command.help.to_string());
        help.append("\n");
    }

    // Cursive captures the mouse so normal selection does not work.
    help.append_styled(format!("{:<8} ", "Shift"), theme::dialog_label());
    help.append("Hold to select text with the mouse\n");

    siv.add_layer(ThemedView::new(
        theme::dialog(),
        Layer::new(
            OnEventView::new(
                Dialog::around(
                    LinearLayout::new(Orientation::Vertical)
                        .child(TextView::new(about))
                        .child(DummyView)
                        .child(TextView::new(help)),
                )
                .title("Help")
                .button("Close", |s| {
                    s.pop_layer();
                })
                .min_width(50),
            )
            .on_event('q', |s| {
                s.pop_layer();
            })
            .on_event(Key::Esc, |s| {
                s.pop_layer();
            }),
        ),
    ));
}

fn close_dialog(siv: &mut Cursive, dialog: &str) -> bool {
    if siv.find_name::<Dialog>(dialog).is_some() {
        siv.pop_layer();
        set_footer(siv, &MAIN_COMMANDS);
        return true;
    }
    false
}

fn close_any_dialog(siv: &mut Cursive) {
    let dialogs = vec![
        DIALOG_NO_DEVICES,
        DIALOG_ADAPTERS,
        DIALOG_PATHS,
        DIALOG_REGISTERS,
        DIALOG_TMU,
        DIALOG_DROM,
    ];

    // This can be on top of the others.
    close_dialog(siv, DIALOG_READING);

    for dialog in dialogs {
        if close_dialog(siv, dialog) {
            break;
        }
    }
}

fn build_dialog_detail(label: &str, width: usize, value: &str) -> impl View {
    let mut line = SpannedString::new();

    line.append_styled(format!("{label:>width$} "), theme::dialog_label());
    line.append(value);

    TextView::new(line)
}

fn authorize_device(siv: &mut Cursive) {
    let devices: &mut SelectView<Device> = &mut siv.find_name(DEVICES).unwrap();

    if let Some(index) = devices.selected_id() {
        let (_, device) = devices.get_item_mut(index).unwrap();

        if device.is_host_router() {
            return;
        }

        if let Some(authorized) = device.authorized() {
            if authorized && device.domain().unwrap().deauthorization().unwrap_or(false) {
                if let Err(err) = tbtools::authorize_device(device, 0) {
                    show_info(siv, &format!("Device de-authorization failed: {err}"));
                }
            } else if !authorized && let Err(err) = tbtools::authorize_device(device, 1) {
                show_info(siv, &format!("Device authorization failed: {err}"));
            }
        }
    }
}

fn devices_empty(siv: &mut Cursive) -> bool {
    let devices: &SelectView<Device> = &siv.find_name(DEVICES).unwrap();
    devices.is_empty()
}

/// Returns `true` if router is selected. If not, tells the user that it is needed.
fn check_router(siv: &mut Cursive) -> bool {
    let selected = {
        let devices: &SelectView<Device> = &siv.find_name(DEVICES).unwrap();
        devices.selection()
    };

    match selected {
        Some(device) if device.is_router() => true,
        Some(_) => {
            show_info(siv, "Only routers have this, please select one first");
            false
        }
        None => false,
    }
}

fn update_adapter_view(siv: &mut Cursive) {
    let devices: &mut SelectView<Device> = &mut siv.find_name(DEVICES).unwrap();

    if let Some(index) = devices.selected_id() {
        let device = devices.get_item_mut(index).unwrap().1;
        let sink = siv.cb_sink().clone();

        siv.call_on_name(VIEW_ADAPTERS, |av: &mut AdapterView| {
            if let Err(err) = device.read_adapters() {
                sink.send(Box::new(move |s: &mut Cursive| {
                    show_info(s, &format!("Failed to read device adapters: {err}"));
                }))
                .unwrap();
            } else if let Some(adapters) = device.adapters_mut() {
                for adapter in adapters.iter_mut() {
                    // The states are useful without these too.
                    let _ = adapter.read_credits();
                }
                av.clear();
                av.add_adapters(adapters);
            }
        });
    }
}

fn build_adapters(siv: &mut Cursive) {
    const COMMANDS: [Command; 3] = [
        Command {
            key: "q/ESC",
            desc: "Close",
            help: "Close the dialog",
            menu: true,
        },
        Command {
            key: "F1",
            desc: "Help",
            help: "Show this help",
            menu: true,
        },
        Command {
            key: "F5",
            desc: "Refresh",
            help: "Refresh adapters from hardware",
            menu: true,
        },
    ];

    if !check_router(siv) {
        return;
    }

    siv.add_layer(ThemedView::new(
        theme::dialog(),
        Layer::new(
            scroll_keys(OnEventView::new(
                Dialog::around(scroll_view(AdapterView::new().with_name(VIEW_ADAPTERS)))
                    .button("Close", |s| {
                        close_dialog(s, DIALOG_ADAPTERS);
                    })
                    .title("Adapters")
                    .title_position(HAlign::Left)
                    .with_name(DIALOG_ADAPTERS),
            ))
            .on_event(Key::F1, |s| {
                build_help(s, "Show adapters and their current states", &COMMANDS);
            })
            .on_event(Key::F5, reading("adapters", update_adapter_view))
            .on_event('q', |s| {
                close_dialog(s, DIALOG_ADAPTERS);
            })
            .on_event(Key::Esc, |s| {
                close_dialog(s, DIALOG_ADAPTERS);
            }),
        )
        .wrap_with(|v| FitView::new(v, footer_height(&COMMANDS))),
    ));

    set_footer(siv, &COMMANDS);
    update_adapter_view(siv);
}

macro_rules! add_field_if_exists {
    ($l:ident, $r:ident, $n:literal) => {{
        if let Some(field) = $r.field_by_name($n) {
            let v = $r.field_value(field);
            $l.add_child(build_dialog_detail(&format!("{}:", $n), 25, &v.to_string()));
        }
    }};
    ($l:ident, $r:ident, $n:literal, $p:literal) => {{
        if let Some(field) = $r.field_by_name($n) {
            let v = $r.field_value(field);
            $l.add_child(build_dialog_detail($p, 25, &v.to_string()));
        }
    }};
}

fn yesno(value: u32) -> &'static str {
    if value > 0 { "Yes" } else { "No" }
}

macro_rules! add_flag_if_exists {
    ($l:ident, $r:ident, $n:literal) => {{
        if let Some(field) = $r.field_by_name($n) {
            let v = yesno($r.field_value(field));
            $l.add_child(build_dialog_detail(&format!("{}:", $n), 25, v));
        }
    }};
    ($l:ident, $r:ident, $n:literal, $p:literal) => {{
        if let Some(field) = $r.field_by_name($n) {
            let v = yesno($r.field_value(field));
            $l.add_child(build_dialog_detail($p, 25, v));
        }
    }};
    ($l:ident, $r:ident, $w:expr, $n:literal, $p:literal) => {{
        if let Some(field) = $r.field_by_name($n) {
            let v = yesno($r.field_value(field));
            $l.add_child(build_dialog_detail($p, $w, v));
        }
    }};
}

fn add_adapter_specific(layout: &mut LinearLayout, width: usize, adapter: &Adapter) {
    match adapter.kind() {
        Type::Usb3GxUp | Type::Usb3GxDown => {
            if let Some(reg) = adapter.register_by_name("ADP_USB3_GX_CS_0") {
                add_flag_if_exists!(layout, reg, width, "V", "Valid:");
            }
        }
        Type::PcieUp | Type::PcieDown => {
            if let Some(reg) = adapter.register_by_name("ADP_PCIE_CS_1") {
                add_flag_if_exists!(layout, reg, width, "EE", "Extended Encapsulation:");
            }
        }
        _ => (),
    }
}

fn view_path(siv: &mut Cursive, path: &PathEntry) {
    let devices: &mut SelectView<Device> = &mut siv.find_name(DEVICES).unwrap();
    let index = devices.selected_id();
    if index.is_none() {
        return;
    }
    let device = devices.get_item_mut(index.unwrap()).unwrap().1;

    view_path_entry(siv, device, path);
}

fn view_path_entry(siv: &mut Cursive, device: &Device, path: &PathEntry) {
    let mut content = LinearLayout::vertical();

    if let Some(adapters) = device.adapters() {
        let mut header = LinearLayout::horizontal();

        let mut left = LinearLayout::vertical();
        let in_hop = path.in_hop();
        let in_adapter = &adapters[(path.in_adapter() - 1) as usize];
        let s = format!("{} / {}", path.in_adapter(), in_adapter.kind());
        left.add_child(build_dialog_detail("Adapter:", 25, &s));
        left.add_child(build_dialog_detail("HopID:", 25, &in_hop.to_string()));

        if let Some(reg) = in_adapter.register_by_name("ADP_CS_4") {
            add_field_if_exists!(left, reg, "Total Buffers");
            add_field_if_exists!(left, reg, "Non-Flow Controlled Buffers", "NFC Buffers:");
        }

        if let Some(reg) = in_adapter.register_by_name("ADP_CS_5") {
            add_field_if_exists!(left, reg, "Link Credits Allocated");
        }

        add_adapter_specific(&mut left, 25, in_adapter);

        let panel = Panel::new(left).title("In").title_position(HAlign::Left);
        header.add_child(panel);

        let mut right = LinearLayout::vertical();
        let out_adapter = &adapters[(path.out_adapter() - 1) as usize];
        let s = format!("{} / {}", path.out_adapter(), out_adapter.kind());
        right.add_child(build_dialog_detail("Adapter:", 15, &s));
        right.add_child(build_dialog_detail(
            "HopID:",
            15,
            &path.out_hop().to_string(),
        ));

        let panel = Panel::new(right).title("Out").title_position(HAlign::Left);
        header.add_child(panel);

        content.add_child(header);

        let mut details = LinearLayout::horizontal();
        let mut left = LinearLayout::vertical();
        let mut right = LinearLayout::vertical();

        if let Some(reg) = in_adapter.path_register_by_offset(in_hop * 2) {
            add_field_if_exists!(left, reg, "Path Credits Allocated");
            add_flag_if_exists!(left, reg, "PM Packet Support");
            add_flag_if_exists!(left, reg, "Valid");
        }

        if let Some(reg) = in_adapter.path_register_by_offset(in_hop * 2 + 1) {
            add_field_if_exists!(left, reg, "Weight");
            add_field_if_exists!(left, reg, "Priority");
            add_flag_if_exists!(left, reg, "Pending Packets");
            add_flag_if_exists!(left, reg, "Counter Enable");
            add_field_if_exists!(left, reg, "Counter ID");
            add_flag_if_exists!(right, reg, "IFC", "Ingress Flow Control:");
            add_flag_if_exists!(right, reg, "ISE", "Ingress Shared Buffering:");
            add_flag_if_exists!(right, reg, "EFC", "Egress Flow Control:");
            add_flag_if_exists!(right, reg, "ESE", "Egress Shared Buffering:");
        }

        details.add_child(left);
        details.add_child(DummyView);
        details.add_child(right);

        let panel = Panel::new(details)
            .title("Details")
            .title_position(HAlign::Left);
        content.add_child(panel);
    }

    siv.add_layer(ThemedView::new(
        theme::dialog(),
        Layer::new(
            OnEventView::new(
                Dialog::around(content)
                    .button("Close", |s| {
                        s.pop_layer();
                    })
                    .title("Path")
                    .title_position(HAlign::Left),
            )
            .on_event('q', |s| {
                s.pop_layer();
            })
            .on_event(Key::Esc, |s| {
                s.pop_layer();
            }),
        ),
    ));
}

fn path_entry(path: &PathEntry, types: &[String]) -> SpannedString<Style> {
    let mut line = SpannedString::new();

    let kind = &types[(path.in_adapter() - 1) as usize];
    let s = format!("{} / {}", path.in_adapter(), kind);
    line.append(format!("{s:<20} "));
    line.append(format!("{:<8}", path.in_hop()));

    line.append("     ");

    let kind = &types[(path.out_adapter() - 1) as usize];
    let s = format!("{} / {}", path.out_adapter(), kind);
    line.append(format!("{s:<20} "));
    line.append(format!("{:<8}", path.out_hop()));

    line
}

fn update_path_view(siv: &mut Cursive) {
    let devices: &mut SelectView<Device> = &mut siv.find_name(DEVICES).unwrap();

    if let Some(index) = devices.selected_id() {
        let device = devices.get_item_mut(index).unwrap().1;
        let sink = siv.cb_sink().clone();

        siv.call_on_name(VIEW_PATHS, |paths: &mut SelectView<PathEntry>| {
            if let Err(err) = device.read_adapters() {
                sink.send(Box::new(move |s: &mut Cursive| {
                    show_info(s, &format!("Failed to read device adapters: {err}"));
                }))
                .unwrap();
            } else if let Some(adapters) = device.adapters_mut() {
                paths.clear();

                let types: Vec<String> = adapters.iter().map(|a| a.kind().to_string()).collect();

                for adapter in adapters.iter_mut() {
                    if adapter.read_paths().is_err() {
                        continue;
                    }

                    if let Some(p) = adapter.paths() {
                        p.iter().for_each(|p| {
                            paths.add_item(path_entry(p, &types), *p);
                        });
                    }
                }
            }
        });
    }
}

fn build_paths(siv: &mut Cursive) {
    const COMMANDS: [Command; 4] = [
        Command {
            key: "q/ESC",
            desc: "Close",
            help: "Close the dialog",
            menu: true,
        },
        Command {
            key: "↵/ENTER",
            desc: "View",
            help: "View details of a selected path",
            menu: true,
        },
        Command {
            key: "F1",
            desc: "Help",
            help: "Show this help",
            menu: true,
        },
        Command {
            key: "F5",
            desc: "Refresh",
            help: "Refresh paths from hardware",
            menu: true,
        },
    ];

    if !check_router(siv) {
        return;
    }

    let mut header = SpannedString::new();
    header.append_styled(
        "In Adapter           In HopID  ⇨  Out Adapter          Out HopID",
        theme::dialog_label(),
    );
    let headers = TextView::new(header);

    let paths = scroll_list(
        SelectView::<PathEntry>::new()
            .on_submit(view_path)
            .with_name(VIEW_PATHS),
    );

    siv.add_layer(ThemedView::new(
        theme::dialog(),
        Layer::new(
            OnEventView::new(
                Dialog::around(LinearLayout::vertical().child(headers).child(paths))
                    .button("Close", |s| {
                        close_dialog(s, DIALOG_PATHS);
                    })
                    .title("Paths")
                    .title_position(HAlign::Left)
                    .with_name(DIALOG_PATHS),
            )
            .on_event(Key::F1, |s| {
                build_help(s, "Show paths through this device", &COMMANDS);
            })
            .on_event(Key::F5, reading("paths", update_path_view))
            .on_event('q', |s| {
                close_dialog(s, DIALOG_PATHS);
            })
            .on_event(Key::Esc, |s| {
                close_dialog(s, DIALOG_PATHS);
            }),
        )
        .wrap_with(|v| FitView::new(v, footer_height(&COMMANDS))),
    ));

    set_footer(siv, &COMMANDS);
    update_path_view(siv);
}

// The full name with the IDs does not fit to the tunnel view.
fn short_name(device: &Device) -> String {
    let mut name = device.kernel_name().to_string();

    if let Some(device_name) = device.device_name() {
        name.push_str(&format!(" {device_name}"));
    }

    printable(&name)
}

fn read_tunnels() -> io::Result<Vec<TunnelEntry>> {
    let devices = Arc::new(match saved() {
        Some(saved) => {
            let devices = saved.state.devices().iter();
            devices
                .filter(|d| d.is_router() || d.is_xdomain())
                .cloned()
                .collect()
        }
        None => tunnel::read_devices(None)?,
    });
    let index = |device: &Device| devices.iter().position(|d| d == device).unwrap();

    Ok(Tunnel::discover_all(&devices)
        .iter()
        .map(|tunnel| {
            let mut hops = Vec::new();

            for path in tunnel.paths() {
                let kind = tunnel.kind().to_string();
                // It is already known what the tunnel is.
                let name = path.name().strip_prefix(&kind).unwrap_or(path.name());

                for (i, hop) in path.hops().iter().enumerate() {
                    hops.push(TunnelHop {
                        path: (i == 0).then(|| name.trim().to_string()),
                        device: index(hop.device()),
                        entry: *hop.entry(),
                    });
                }
            }

            let remote = [tunnel.src_adapter(), tunnel.dst_adapter()]
                .into_iter()
                .find_map(|adapter| adapter.downstream_xdomain(&devices))
                .map(short_name);

            TunnelEntry {
                kind: tunnel.kind(),
                bidirectional: tunnel.bidirectional(),
                src: (index(tunnel.src_device()), tunnel.src_adapter().adapter()),
                dst: (index(tunnel.dst_device()), tunnel.dst_adapter().adapter()),
                remote,
                details: tunnel.details().map_err(|err| err.to_string()),
                hops,
                devices: devices.clone(),
            }
        })
        .collect())
}

impl TunnelEntry {
    fn is_same(&self, other: &Self) -> bool {
        let first = |t: &Self| (t.hops[0].entry.in_adapter(), t.hops[0].entry.in_hop());

        self.kind == other.kind
            && self.devices[self.src.0] == other.devices[other.src.0]
            && first(self) == first(other)
    }

    /// Returns the most important detail to be shown in the list.
    fn summary(&self) -> String {
        match &self.details {
            Ok(Some(Details::Usb3Gx {
                allocated_up,
                allocated_down,
            })) => format!("↑ {allocated_up} ↓ {allocated_down} Mb/s"),
            Ok(Some(Details::Usb3Gt {
                tx_rate, rx_rate, ..
            })) => format!("↑ {rx_rate} ↓ {tx_rate}"),
            Ok(Some(Details::DisplayPort { link_rate, lanes })) => {
                format!("{link_rate} Mb/s x {lanes}")
            }
            Ok(Some(Details::DisplayPortBandwidth { allocated, .. })) => {
                format!("{allocated} Mb/s")
            }
            Ok(None) => self.remote.clone().unwrap_or_default(),
            Err(err) => err.clone(),
        }
    }

    /// Returns everything known about the tunnel as label and value pairs.
    fn fields(&self) -> Vec<(&'static str, String)> {
        let end = |(device, adapter): (usize, u8)| {
            format!("{}, adapter {adapter}", short_name(&self.devices[device]))
        };
        let mbps = |bw: &u32| format!("{bw} Mb/s");

        let mut fields = vec![("From:", end(self.src)), ("To:", end(self.dst))];

        if let Some(remote) = &self.remote {
            fields.push(("XDomain:", remote.clone()));
        }

        match &self.details {
            Ok(Some(Details::Usb3Gx {
                allocated_up,
                allocated_down,
            })) => fields.extend([
                ("Allocated Upstream:", mbps(allocated_up)),
                ("Allocated Downstream:", mbps(allocated_down)),
            ]),
            Ok(Some(Details::Usb3Gt {
                down_index,
                up_index,
                host_controller,
                port_number,
                tx_rate,
                rx_rate,
            })) => fields.extend([
                ("Downstream Port Index:", down_index.to_string()),
                ("Upstream Port Index:", up_index.to_string()),
                ("Host Controller Index:", host_controller.to_string()),
                ("Gen T Port Number:", port_number.to_string()),
                ("Active Tx Link Rate:", tx_rate.clone()),
                ("Active Rx Link Rate:", rx_rate.clone()),
            ]),
            Ok(Some(Details::DisplayPort { link_rate, lanes })) => {
                fields.push(("Link Rate:", format!("{link_rate} Mb/s x {lanes}")));
            }
            Ok(Some(Details::DisplayPortBandwidth {
                group,
                estimated,
                allocated,
                requested,
            })) => fields.extend([
                ("Bandwidth Group:", group.to_string()),
                ("Estimated Bandwidth:", mbps(estimated)),
                ("Allocated Bandwidth:", mbps(allocated)),
                ("Requested Bandwidth:", mbps(requested)),
            ]),
            Ok(None) => (),
            Err(err) => fields.push(("Error:", err.clone())),
        }

        fields
    }
}

fn tunnel_entry(tunnel: &TunnelEntry) -> String {
    let end = |(device, adapter): (usize, u8)| {
        format!("{:<8} {adapter:<7}", tunnel.devices[device].kernel_name())
    };
    let arrow = if tunnel.bidirectional { "⇔" } else { "⇒" };

    format!(
        "{:<11} {} {arrow}  {} {}",
        tunnel.kind.to_string(),
        end(tunnel.src),
        end(tunnel.dst),
        tunnel.summary(),
    )
}

fn view_tunnel_hop(siv: &mut Cursive, tunnel: &TunnelEntry, index: usize) {
    let hop = &tunnel.hops[index];
    view_path_entry(siv, &tunnel.devices[hop.device], &hop.entry);
}

fn view_tunnel(siv: &mut Cursive, tunnel: &Arc<TunnelEntry>) {
    let mut details = LinearLayout::vertical();
    for (label, value) in tunnel.fields() {
        details.add_child(build_dialog_detail(label, 22, &value));
    }

    let mut hops = SelectView::<usize>::new();
    for (i, hop) in tunnel.hops.iter().enumerate() {
        let device = &tunnel.devices[hop.device];
        let adapter = |num: u8| {
            let kind = device.adapter(num).map(|a| a.kind().to_string());
            format!("{num} / {}", kind.unwrap_or_default())
        };

        hops.add_item(
            format!(
                "{:<7} {:<8} {:<20} {:<5} ⇨  {:<20} {:<5}",
                hop.path.as_deref().unwrap_or_default(),
                device.kernel_name(),
                adapter(hop.entry.in_adapter()),
                hop.entry.in_hop(),
                adapter(hop.entry.out_adapter()),
                hop.entry.out_hop(),
            ),
            i,
        );
    }

    let shown = tunnel.clone();
    hops.set_on_submit(move |s, index| view_tunnel_hop(s, &shown, *index));

    let mut header = SpannedString::new();
    header.append_styled(
        "Path    Router   In Adapter           HopID ⇨  Out Adapter          HopID",
        theme::dialog_label(),
    );

    siv.add_layer(ThemedView::new(
        theme::dialog(),
        Layer::new(
            OnEventView::new(
                Dialog::around(
                    LinearLayout::vertical()
                        .child(details)
                        .child(DummyView)
                        .child(TextView::new(header))
                        .child(scroll_list(hops).max_height(12)),
                )
                .button("Close", |s| {
                    s.pop_layer();
                })
                .title(format!("{} tunnel", tunnel.kind))
                .title_position(HAlign::Left),
            )
            .on_event('q', |s| {
                s.pop_layer();
            })
            .on_event(Key::Esc, |s| {
                s.pop_layer();
            }),
        ),
    ));
}

fn set_tunnel_status(siv: &mut Cursive, status: &str) {
    siv.call_on_name(VIEW_TUNNELS_STATUS, |tv: &mut TextView| {
        tv.set_content(status);
    });
}

fn set_tunnels(siv: &mut Cursive, tunnels: io::Result<Vec<TunnelEntry>>) {
    let state = &mut state(siv).tunnels;
    state.reading = false;
    let again = state.again;
    state.again = false;

    remove_progress(siv, DIALOG_READING_TUNNELS);

    // The dialog may be closed already.
    let Some(mut list) = siv.find_name::<SelectView<Arc<TunnelEntry>>>(VIEW_TUNNELS) else {
        return;
    };

    let was_empty = list.is_empty();
    let selected = list.selection();
    list.clear();

    let status = match tunnels {
        Ok(tunnels) => {
            for tunnel in tunnels {
                list.add_item(tunnel_entry(&tunnel), Arc::new(tunnel));
            }
            if list.is_empty() {
                String::from("No tunnels found")
            } else {
                String::new()
            }
        }
        Err(err) => format!("Failed to read the tunnels: {err}"),
    };

    let index = selected
        .and_then(|selected| list.iter().position(|(_, t)| t.is_same(&selected)))
        .unwrap_or(0);
    let _ = list.set_selection(index);

    let is_empty = list.is_empty();
    drop(list);
    set_tunnel_status(siv, &status);

    // Enter would close the dialog if the focus stays on the button.
    if was_empty && !is_empty {
        siv.call_on_name(DIALOG_TUNNELS, |d: &mut Dialog| {
            d.set_focus(DialogFocus::Content);
        });
        let _ = siv.focus_name(VIEW_TUNNELS);
    }

    if again {
        update_tunnel_view(siv);
    }
}

fn update_tunnel_view(siv: &mut Cursive) {
    if siv
        .find_name::<SelectView<Arc<TunnelEntry>>>(VIEW_TUNNELS)
        .is_none()
    {
        return;
    }

    set_tunnel_status(siv, "Reading tunnels...");

    let state = &mut state(siv).tunnels;
    if state.reading {
        state.again = true;
        return;
    }
    state.reading = true;

    let sink = siv.cb_sink().clone();

    thread::spawn(move || {
        let tunnels = read_tunnels();
        // Fails only if we are exiting.
        let _ = sink.send(Box::new(move |s: &mut Cursive| set_tunnels(s, tunnels)));
    });
}

/// Shows a dialog while something runs in another thread. Runs `close` if the user does not want to
/// wait for it.
fn add_progress(siv: &mut Cursive, name: &str, text: &str, close: fn(&mut Cursive)) {
    siv.add_layer(ThemedView::new(
        theme::dialog(),
        Layer::new(
            OnEventView::new(Dialog::around(TextView::new(text)).with_name(name))
                .on_pre_event(EventTrigger::any(), |_| ())
                .on_pre_event('q', close)
                .on_pre_event(Key::Esc, close),
        ),
    ));
}

fn remove_progress(siv: &mut Cursive, name: &str) {
    if let Some(layer) = siv.screen_mut().find_layer_from_name(name) {
        siv.screen_mut().remove_layer(layer);
    }
}

/// Runs `save` in another thread because reading the registers takes a while. Shows what it returns
/// when it is done, also if the user closed the dialog already.
fn save_in_background(
    siv: &mut Cursive,
    what: &str,
    save: impl FnOnce() -> String + Send + 'static,
) {
    add_progress(siv, DIALOG_SAVING, &format!("Saving {what}..."), |s| {
        s.pop_layer();
    });

    let sink = siv.cb_sink().clone();

    thread::spawn(move || {
        let text = save();
        // Fails only if we are exiting.
        let _ = sink.send(Box::new(move |s: &mut Cursive| {
            remove_progress(s, DIALOG_SAVING);
            show_info(s, &text);
        }));
    });
}

/// Same as [`update_tunnel_view()`] but this is for when the user asked for it. The view is also
/// updated when devices come and go, and a dialog would only be in the way then.
fn read_tunnel_view(siv: &mut Cursive) {
    fn close(siv: &mut Cursive) {
        siv.pop_layer();
        close_dialog(siv, DIALOG_TUNNELS);
    }

    update_tunnel_view(siv);

    if saved().is_some() {
        return;
    }
    set_tunnel_status(siv, "");

    add_progress(siv, DIALOG_READING_TUNNELS, "Reading tunnels...", close);
}

fn build_tunnels(siv: &mut Cursive) {
    const COMMANDS: [Command; 4] = [
        Command {
            key: "q/ESC",
            desc: "Close",
            help: "Close the dialog",
            menu: true,
        },
        Command {
            key: "↵/ENTER",
            desc: "View",
            help: "View paths of the selected tunnel or details of the selected hop",
            menu: true,
        },
        Command {
            key: "F1",
            desc: "Help",
            help: "Show this help",
            menu: true,
        },
        Command {
            key: "F5",
            desc: "Refresh",
            help: "Refresh tunnels from hardware",
            menu: true,
        },
    ];

    if devices_empty(siv) {
        return;
    }

    let mut header = SpannedString::new();
    header.append_styled(
        "Type        Router   Adapter ⇨  Router   Adapter Details",
        theme::dialog_label(),
    );

    let tunnels = scroll_list(
        SelectView::<Arc<TunnelEntry>>::new()
            .on_submit(view_tunnel)
            .with_name(VIEW_TUNNELS),
    );

    siv.add_layer(ThemedView::new(
        theme::dialog(),
        Layer::new(
            OnEventView::new(
                Dialog::around(
                    LinearLayout::vertical()
                        .child(TextView::new(header))
                        .child(tunnels)
                        .child(TextView::new("").with_name(VIEW_TUNNELS_STATUS))
                        .min_width(70),
                )
                .button("Close", |s| {
                    close_dialog(s, DIALOG_TUNNELS);
                })
                .title("Tunnels")
                .title_position(HAlign::Left)
                .with_name(DIALOG_TUNNELS),
            )
            .on_event(Key::F1, |s| {
                build_help(s, "Show tunnels of all domains", &COMMANDS);
            })
            .on_event(Key::F5, read_tunnel_view)
            .on_event('q', |s| {
                close_dialog(s, DIALOG_TUNNELS);
            })
            .on_event(Key::Esc, |s| {
                close_dialog(s, DIALOG_TUNNELS);
            }),
        )
        .wrap_with(|v| FitView::new(v, footer_height(&COMMANDS))),
    ));

    set_footer(siv, &COMMANDS);
    read_tunnel_view(siv);
}

/// What the register view shows.
#[derive(Clone, Copy, PartialEq)]
enum RegisterSpace {
    Config(ConfigSpace),
    Sideband,
}

impl RegisterSpace {
    fn has_adapters(&self) -> bool {
        !matches!(
            self,
            Self::Config(ConfigSpace::Unknown) | Self::Config(ConfigSpace::Router)
        )
    }
}

#[derive(Clone)]
enum ListedRegister {
    Config(Register),
    Sideband(SidebandRegister),
}

impl ListedRegister {
    fn name(&self) -> Option<&str> {
        match self {
            Self::Config(reg) => reg.name(),
            Self::Sideband(reg) => reg.name(),
        }
    }
}

fn list_header(space: &ConfigSpace) -> String {
    match *space {
        ConfigSpace::Unknown => String::from(""),
        ConfigSpace::Router | ConfigSpace::Adapter => {
            String::from("Offset Relative CapID VSEC Value    Name")
        }
        ConfigSpace::Path => String::from("Offset Relative HopID Value    Name"),
        ConfigSpace::Counters => String::from("Offset Relative CounterID Value"),
    }
}

fn list_entry(space: &ConfigSpace, reg: &Register) -> SpannedString<Style> {
    let mut entry = SpannedString::new();

    let offset = format!("{:04x}", reg.offset());
    let relative_offset = format!("{:04}", reg.relative_offset());
    let cap_id = format!("{:x}", reg.cap_id());
    let vs_cap_id = format!("{:x}", reg.vs_cap_id());
    let value = format!("{:08x}", reg.value());
    let name = if let Some(name) = reg.name() {
        format!(" {name}")
    } else {
        String::from("")
    };

    let line = match *space {
        ConfigSpace::Unknown => panic!(),
        ConfigSpace::Router | ConfigSpace::Adapter => {
            format!("{offset:<6} {relative_offset:<8} {cap_id:<5} {vs_cap_id:<4} {value}{name}")
        }
        ConfigSpace::Path => {
            format!("{offset:<6} {relative_offset:<8} {cap_id:<5} {value}{name}")
        }
        ConfigSpace::Counters => {
            format!("{offset:<6} {relative_offset:<8} {cap_id:<9} {value}",)
        }
    };

    if reg.is_changed() {
        entry.append_styled(format!("{line}*"), theme::register_changed());
    } else {
        entry.append(line);
    }

    entry
}

/// Formats double word of a sideband register, leaving out what is past the end of it.
fn sideband_value(reg: &SidebandRegister, index: usize) -> String {
    let value = reg.dwords()[index];
    let width = (reg.bytes().len() - index * 4).min(4) * 2;

    format!("{value:0width$x}")
}

fn sideband_opcode(reg: &SidebandRegister) -> Option<String> {
    let value = *reg.dwords().first()?;

    // There is nothing to show if the previous operation completed successfully.
    (reg.offset() == sideband::OPCODE && value != 0).then(|| Opcode(value).to_string())
}

fn sideband_list_entry(reg: &SidebandRegister) -> String {
    let mut value = sideband_value(reg, 0);
    if reg.bytes().len() > 4 {
        value.push('…');
    }

    let mut line = format!(
        "{:<6} {:<4} {value:<9} {}",
        format!("{:02x}", reg.offset()),
        reg.bytes().len(),
        reg.name().unwrap_or_default()
    );
    if let Some(opcode) = sideband_opcode(reg) {
        line.push_str(&format!(" ({opcode})"));
    }

    line
}

fn selected_space(siv: &mut Cursive) -> RegisterSpace {
    match siv.find_name::<SelectView<RegisterSpace>>("spaces") {
        Some(spaces) => *spaces.selection().unwrap(),
        // There is nothing to select from for retimers.
        None => RegisterSpace::Sideband,
    }
}

fn selected_adapter<'a>(siv: &mut Cursive, device: &'a mut Device) -> &'a mut Adapter {
    let adapters = siv.find_name::<SelectView<u8>>("adapters").unwrap();
    let adapter = adapters.selection().unwrap();

    device.adapter_mut(*adapter).unwrap()
}

/// Lists the adapters that have registers in the selected space.
fn populate_adapters(siv: &mut Cursive) {
    let space = selected_space(siv);
    let devices: &mut SelectView<Device> = &mut siv.find_name(DEVICES).unwrap();
    let Some(index) = devices.selected_id() else {
        return;
    };
    let device = devices.get_item_mut(index).unwrap().1;

    let adapters: &mut SelectView<u8> = &mut siv.find_name("adapters").unwrap();
    let previous = adapters.selection();
    adapters.clear();

    for adapter in device.adapters().into_iter().flatten() {
        if !adapter.is_valid() || (space == RegisterSpace::Sideband && !adapter.has_sideband()) {
            continue;
        }

        let kind = if adapter.is_lane0() {
            String::from("Lane 0")
        } else if adapter.is_lane1() {
            String::from("Lane 1")
        } else {
            adapter.kind().to_string()
        };
        adapters.add_item(format!("{} / {kind}", adapter.adapter()), adapter.adapter());
    }

    let index = previous.and_then(|p| adapters.iter().position(|(_, a)| *a == *p));
    if let Some(index) = index {
        let _ = adapters.set_selection(index);
    }
}

/// Lists the USB4 port and its retimers.
fn populate_targets(siv: &mut Cursive) {
    let devices: &SelectView<Device> = &siv.find_name(DEVICES).unwrap();
    let Some(device) = devices.selection() else {
        return;
    };

    let targets: &mut SelectView<Option<u8>> = &mut siv.find_name("targets").unwrap();
    targets.clear();
    targets.add_item("USB4 port", None);

    let adapters: &SelectView<u8> = &siv.find_name("adapters").unwrap();
    let Some(adapter) = adapters.selection() else {
        return;
    };

    // The kernel does not know the retimers of an unmanaged port so allow selecting any of them.
    if device
        .adapter(*adapter)
        .is_some_and(|a| a.is_managed() == Some(false))
    {
        for index in 1..=6 {
            targets.add_item(format!("Retimer {index}"), Some(index));
        }
        return;
    }

    let mut retimers: Vec<_> = devices
        .iter()
        .map(|(_, d)| d)
        .filter(|d| {
            d.kind() == Kind::Retimer
                && d.domain_index() == device.domain_index()
                && d.route() == device.route()
                && d.adapter_num() == *adapter
        })
        .map(|d| d.index())
        .collect();
    retimers.sort_unstable();

    for index in retimers {
        targets.add_item(format!("Retimer {index}"), Some(index));
    }
}

fn retimer_sideband(device: &Device) -> io::Result<Sideband> {
    let address = Address::Retimer {
        domain: device.domain_index() as u8,
        route: device.route(),
        adapter: device.adapter_num(),
        index: device.index(),
    };
    match saved() {
        Some(saved) => saved.state.sideband(&address),
        None => Sideband::new(&address),
    }
}

fn read_sideband(siv: &mut Cursive, device: &mut Device) -> io::Result<Sideband> {
    let Some(targets) = siv.find_name::<SelectView<Option<u8>>>("targets") else {
        // The selection may have moved to another device if the retimer was unplugged.
        if device.kind() != Kind::Retimer {
            return Err(io::Error::other("the retimer is gone"));
        }
        return retimer_sideband(device);
    };

    let adapter = selected_adapter(siv, device);

    match targets.selection().as_deref() {
        Some(Some(index)) => adapter.retimer_sideband(*index),
        _ => adapter.sideband(),
    }
}

fn read_sideband_registers(siv: &mut Cursive, device: &mut Device) {
    let sideband = read_sideband(siv, device);

    let regs = match sideband {
        Ok(sideband) => sideband.registers().to_vec(),
        Err(err) => {
            show_info(siv, &format!("Failed to read sideband registers: {err}"));
            // Do not leave registers of another target there.
            Vec::new()
        }
    };

    show_registers(
        siv,
        "Offset Size Value     Name",
        regs.into_iter()
            .map(|r| (sideband_list_entry(&r).into(), ListedRegister::Sideband(r)))
            .collect(),
    );
}

fn show_registers(
    siv: &mut Cursive,
    header: &str,
    regs: Vec<(SpannedString<Style>, ListedRegister)>,
) {
    let headers: &mut TextView = &mut siv.find_name("headers").unwrap();
    headers.set_content(SpannedString::styled(header, theme::dialog_label()));

    let registers: &mut SelectView<ListedRegister> = &mut siv.find_name(VIEW_REGISTERS).unwrap();
    registers.clear();

    if !regs.is_empty() {
        registers.add_all(regs);

        let cb = registers.set_selection(0);
        cb(siv);
    }
}

fn read_registers(siv: &mut Cursive) {
    let devices: &mut SelectView<Device> = &mut siv.find_name(DEVICES).unwrap();

    if let Some(index) = devices.selected_id() {
        let device = devices.get_item_mut(index).unwrap().1;

        let RegisterSpace::Config(space) = selected_space(siv) else {
            read_sideband_registers(siv, device);
            return;
        };
        let adapter = selected_adapter(siv, device);

        let hw_regs = match space {
            ConfigSpace::Unknown => None,

            ConfigSpace::Router => {
                if let Err(err) = device.read_registers() {
                    show_info(siv, &format!("Failed to read device registers: {err}"));
                    return;
                }

                device.registers()
            }

            ConfigSpace::Adapter => {
                if let Err(err) = adapter.read_registers() {
                    show_info(siv, &format!("Failed to read adapter registers: {err}"));
                    return;
                }

                adapter.registers()
            }

            ConfigSpace::Path => {
                if let Err(err) = adapter.read_paths() {
                    show_info(siv, &format!("Failed to read adapter paths : {err}"));
                    return;
                }

                adapter.path_registers()
            }

            ConfigSpace::Counters => {
                if let Err(err) = adapter.read_counters() {
                    show_info(siv, &format!("Failed to read adapter counters : {err}"));
                    return;
                }

                adapter.counter_registers()
            }
        };

        // We clone the hardware register for simplicity. Probably could use some fancy RefCell<T>
        // directly but for now every time a register needs to be written back to the hardware, we
        // should first update the actual register (device or adapter) before calling the
        // write_changed().
        let regs = hw_regs
            .into_iter()
            .flatten()
            .map(|r| (list_entry(&space, r), ListedRegister::Config(r.clone())))
            .collect();
        show_registers(siv, &list_header(&space), regs);
    }
}

fn search_registers(siv: &mut Cursive) {
    let registers: &SelectView<ListedRegister> = &siv.find_name(VIEW_REGISTERS).unwrap();
    if registers.is_empty() {
        return;
    }

    siv.add_layer(ThemedView::new(
        theme::dialog(),
        Layer::new(
            OnEventView::new(
                Dialog::new()
                    .title("Search")
                    .content(EditView::new().with_name("register_name").fixed_width(20))
                    .button("Search", |s| {
                        let search = s
                            .call_on_name("register_name", |ev: &mut EditView| {
                                ev.get_content().to_lowercase()
                            })
                            .unwrap();

                        let registers: &mut SelectView<ListedRegister> =
                            &mut s.find_name(VIEW_REGISTERS).unwrap();
                        let mut index = None;

                        for (i, (_, reg)) in registers.iter_mut().enumerate() {
                            if let Some(name) = reg.name()
                                && name.to_lowercase().contains(&search)
                            {
                                index = Some(i);
                                break;
                            }
                        }

                        if let Some(index) = index {
                            // update the scroll accordingly.
                            let cb = registers.set_selection(index);
                            cb(s);
                        }

                        s.pop_layer();
                    })
                    .button("Cancel", |s| {
                        s.pop_layer();
                    }),
            )
            .on_event(Key::Esc, |s| {
                s.pop_layer();
            }),
        ),
    ));
}

fn write_changed(siv: &mut Cursive) -> bool {
    let devices: &mut SelectView<Device> = &mut siv.find_name(DEVICES).unwrap();
    let index = devices.selected_id().unwrap();
    let device = devices.get_item_mut(index).unwrap().1;

    if selected_space(siv) == RegisterSpace::Config(ConfigSpace::Router) {
        if let Err(err) = device.write_changed() {
            show_info(siv, &format!("Failed to write registers: {err}"));
            return false;
        }
    } else {
        let adapter = selected_adapter(siv, device);

        if let Err(err) = adapter.write_changed() {
            show_info(siv, &format!("Failed to write adapter registers: {err}"));
            return false;
        }
    }

    true
}

fn write_registers(siv: &mut Cursive) {
    if selected_space(siv) == RegisterSpace::Sideband {
        show_info(siv, "Sideband registers are read-only");
        return;
    }

    if write_changed(siv) {
        read_registers(siv);
    }
}

fn build_field_detail(
    bitfields: &dyn BitFields<u32>,
    field: &BitField,
    previous: Option<&dyn BitFields<u32>>,
) -> impl View {
    let mut line = SpannedString::new();

    line.append(" ");
    line.append(format!(
        "[{:>02}:{:>02}] ",
        field.range().start(),
        field.range().end()
    ));

    let value = bitfields.field(field.name());

    line.append_styled(format!("{value:>#10x} "), theme::field_value());

    line.append_styled(field.name().to_string(), theme::dialog_label());
    if let Some(short_name) = field.short_name() {
        line.append(" (");
        line.append_styled(short_name.to_string(), theme::field_shortname());
        line.append(")");
    }

    if let Some(value_name) = field.value_name(value) {
        line.append(" → ");
        line.append_styled(value_name.to_string(), theme::field_value());
    }

    if let Some(previous) = previous.map(|p| p.field(field.name()))
        && previous != value
    {
        line.append_styled(format!(" (was {previous:#x})"), theme::register_changed());
    }

    TextView::new(line)
}

fn populate_fields(siv: &mut Cursive, reg: &Register) {
    siv.call_on_name(VIEW_REGISTERS_FIELDS, |l: &mut LinearLayout| {
        l.clear();

        l.add_child(build_dialog_detail(
            "Char:",
            16,
            &util::bytes_to_ascii(&reg.value().to_be_bytes()),
        ));

        add_fields(l, reg);
    });
}

fn add_fields(l: &mut LinearLayout, reg: &dyn BitFields<u32>) {
    if let Some(fields) = reg.fields() {
        let mut v = LinearLayout::vertical();

        for field in fields {
            v.add_child(build_field_detail(reg, field, None));
        }

        let p = Panel::new(v).title("Fields").title_position(HAlign::Left);
        l.add_child(DummyView);
        l.add_child(p);
    }
}

fn enable_update_button(d: &mut Dialog, enable: bool) {
    for b in d.buttons_mut() {
        if b.label() == "<Update>" {
            b.set_enabled(enable);
            break;
        }
    }
}

fn update_dialog_title(d: &mut Dialog, r: &Register) {
    let mut title = String::from("Register");
    if let Some(name) = r.name() {
        title.push_str(&format!(": {name}"));
    }
    if r.is_changed() {
        title.push('*');
    }
    d.set_title(title);
}

fn edit_register(siv: &mut Cursive, text: &str, base: usize) {
    let registers: &mut SelectView<ListedRegister> = &mut siv.find_name(VIEW_REGISTERS).unwrap();
    if let Some(index) = registers.selected_id()
        && let Some((_, ListedRegister::Config(reg))) = registers.get_item_mut(index)
    {
        let mut r = reg.clone();

        if let Ok(value) = u32::from_str_radix(text, base as u32) {
            r.set_value(value);

            siv.call_on_name(VIEW_REGISTERS_DIALOG, |d: &mut Dialog| {
                update_dialog_title(d, &r);
                enable_update_button(d, true);
            });

            // Now update the other edit field as well.
            if base == 2 {
                siv.call_on_name(VIEW_REGISTERS_HEX_EDIT, |e: &mut NumberEditView| {
                    e.set_content(format!("{value:08x}"));
                });
            } else {
                siv.call_on_name(VIEW_REGISTERS_BIN_EDIT, |e: &mut NumberEditView| {
                    e.set_content(format!("{value:032b}"));
                });
            }
        } else {
            // Disable the "Update" button if the content is not valid.
            siv.call_on_name(VIEW_REGISTERS_DIALOG, |d: &mut Dialog| {
                enable_update_button(d, false);
            });
        }

        populate_fields(siv, &r);
    }
}

fn update_register(siv: &mut Cursive) {
    let registers: &mut SelectView<ListedRegister> = &mut siv.find_name(VIEW_REGISTERS).unwrap();
    if let Some(index) = registers.selected_id()
        && let Some((entry, ListedRegister::Config(reg))) = registers.get_item_mut(index)
    {
        // Since VIEW_REGISTERS contains a copy of the actual registers we need to find out the
        // matching hardware register again here and update it along with the copy.
        let devices: &mut SelectView<Device> = &mut siv.find_name(DEVICES).unwrap();
        let index = devices.selected_id().unwrap();
        let device = devices.get_item_mut(index).unwrap().1;
        let offset = reg.offset();
        let RegisterSpace::Config(space) = selected_space(siv) else {
            return;
        };

        let hw_reg = match space {
            ConfigSpace::Unknown => panic!(),
            ConfigSpace::Router => device.register_by_offset_mut(offset),
            ConfigSpace::Adapter => {
                let adapter = selected_adapter(siv, device);
                adapter.register_by_offset_mut(offset)
            }

            ConfigSpace::Path => {
                let adapter = selected_adapter(siv, device);
                adapter.path_register_by_offset_mut(offset)
            }

            ConfigSpace::Counters => {
                let adapter = selected_adapter(siv, device);
                adapter.counter_register_by_offset_mut(offset)
            }
        };

        siv.call_on_name(VIEW_REGISTERS_HEX_EDIT, |e: &mut NumberEditView| {
            if let Some(value) = util::parse_hex::<u32>(&e.get_content())
                && let Some(hw_reg) = hw_reg
            {
                hw_reg.set_value(value);
                reg.set_value(value);
                *entry = list_entry(&space, reg);
            }
        });
    }
}

const REGISTER_COMMANDS: [Command; 3] = [
    Command {
        key: "q/ESC",
        desc: "Close",
        help: "Close the dialog",
        menu: true,
    },
    Command {
        key: "F1",
        desc: "Help",
        help: "Show this help",
        menu: true,
    },
    Command {
        key: "←/→",
        desc: "Prev/Next",
        help: "Previous or next register, if this one is not being edited",
        menu: true,
    },
];

fn register_commands(writable: bool) -> Vec<Command<'static>> {
    let mut commands = vec![
        Command {
            key: "q/ESC",
            desc: "Close",
            help: "Close the dialog",
            menu: true,
        },
        Command {
            key: "↑/k",
            desc: "Up",
            help: "Move up one register",
            menu: false,
        },
        Command {
            key: "↓/j",
            desc: "Down",
            help: "Move down one register",
            menu: false,
        },
        Command {
            key: "Tab",
            desc: "Focus",
            help: "Change focus to another component",
            menu: false,
        },
        Command {
            key: "↵/ENTER",
            desc: "Select",
            help: "Read registers or view details of a selected register",
            menu: true,
        },
        Command {
            key: "F1",
            desc: "Help",
            help: "Show this help",
            menu: true,
        },
        Command {
            key: "F5",
            desc: "Refresh",
            help: "Read registers from hardware",
            menu: true,
        },
        Command {
            key: "f/F6",
            desc: "Search",
            help: "Search for given register",
            menu: true,
        },
    ];

    if writable {
        commands.push(Command {
            key: "F7",
            desc: "Write",
            help: "Write changed registers back to the hardware",
            menu: true,
        });
    }

    commands
}

fn close_register(siv: &mut Cursive, writable: bool) {
    siv.pop_layer();
    set_footer(siv, &register_commands(writable));
}

/// Moves the selection in the register list and shows details of the new register instead.
fn change_register(siv: &mut Cursive, forward: bool, writable: bool) {
    let next = siv.call_on_name(
        VIEW_REGISTERS,
        |registers: &mut SelectView<ListedRegister>| {
            let selected = registers.selected_id()?;
            let row = if forward {
                selected + 1
            } else {
                selected.checked_sub(1)?
            };
            let reg = registers.get_item(row)?.1.clone();
            Some((registers.set_selection(row), reg))
        },
    );

    if let Some((cb, reg)) = next.flatten() {
        close_register(siv, writable);
        cb(siv);
        // The list only scrolls to the selection when it gets an event or focus.
        let _ = siv.focus_name(VIEW_REGISTERS);
        view_listed_register(siv, &reg, writable);
    }
}

fn view_listed_register(siv: &mut Cursive, reg: &ListedRegister, writable: bool) {
    match reg {
        ListedRegister::Config(reg) => view_register(siv, reg, writable),
        ListedRegister::Sideband(reg) => view_sideband_register(siv, reg, writable),
    }
}

/// Returns `true` if left and right should select another register.
///
/// They are also used to move inside the edit fields and between the buttons. Selecting another
/// register would lose the changes too.
fn can_change_register(d: &mut Dialog, value: u32) -> bool {
    let mut unchanged = |name: &str, text: String| {
        d.call_on_name(name, |e: &mut NumberEditView| *e.get_content() == text)
            .unwrap_or(true)
    };

    unchanged(VIEW_REGISTERS_HEX_EDIT, format!("{value:08x}"))
        && unchanged(VIEW_REGISTERS_BIN_EDIT, format!("{value:032b}"))
        && matches!(d.focus(), DialogFocus::Button(_))
}

fn add_register_dialog(siv: &mut Cursive, dialog: Dialog, value: Option<u32>, writable: bool) {
    let change = |forward: bool| {
        move |d: &mut NamedView<Dialog>, _: &Event| {
            if let Some(value) = value
                && !can_change_register(&mut d.get_mut(), value)
            {
                return None;
            }
            Some(EventResult::with_cb(move |s| {
                change_register(s, forward, writable)
            }))
        }
    };

    siv.add_layer(ThemedView::new(
        theme::dialog(),
        Layer::new(
            OnEventView::new(dialog.with_name(VIEW_REGISTERS_DIALOG))
                .on_pre_event_inner(Key::Left, change(false))
                .on_pre_event_inner(Key::Right, change(true))
                .on_event(Key::F1, |s| {
                    build_help(s, "View details of the register", &REGISTER_COMMANDS);
                })
                .on_event('q', move |s| close_register(s, writable))
                .on_event(Key::Esc, move |s| close_register(s, writable)),
        ),
    ));

    set_footer(siv, &REGISTER_COMMANDS);
}

fn view_sideband_register(siv: &mut Cursive, reg: &SidebandRegister, writable: bool) {
    const DWORDS_PER_ROW: usize = 4;

    let mut l = LinearLayout::vertical();
    let bytes = reg.bytes();

    l.add_child(build_dialog_detail(
        "Offset:",
        16,
        &format!("0x{:02x}", reg.offset()),
    ));
    l.add_child(build_dialog_detail(
        "Size:",
        16,
        &format!("{} bytes", bytes.len()),
    ));

    if bytes.len() <= 4 {
        let binary: Vec<_> = bytes.iter().rev().map(|b| format!("{b:08b}")).collect();

        l.add_child(build_dialog_detail(
            "Hex:",
            16,
            &format!("0x{}", sideband_value(reg, 0)),
        ));
        l.add_child(build_dialog_detail(
            "Binary:",
            16,
            &format!("0b{}", binary.join(" ")),
        ));
        l.add_child(build_dialog_detail(
            "Char:",
            16,
            &util::bytes_to_ascii(bytes),
        ));
        if let Some(opcode) = sideband_opcode(reg) {
            l.add_child(build_dialog_detail("Operation:", 16, &opcode));
        }
    } else {
        l.add_child(DummyView);

        for (i, row) in bytes.chunks(DWORDS_PER_ROW * 4).enumerate() {
            let first = i * DWORDS_PER_ROW;
            let values: Vec<_> = (first..first + row.len().div_ceil(4))
                .map(|index| sideband_value(reg, index))
                .collect();

            l.add_child(build_dialog_detail(
                &format!("{first}:"),
                4,
                &format!("{:<35}  {}", values.join(" "), util::bytes_to_ascii(row)),
            ));
        }
    }

    add_fields(&mut l, reg);

    add_register_dialog(
        siv,
        Dialog::around(l)
            .title(format!("Register: {reg}"))
            .title_position(HAlign::Left)
            .button("Close", move |s| close_register(s, writable)),
        None,
        writable,
    );
}

fn view_register(siv: &mut Cursive, reg: &Register, writable: bool) {
    let mut l = LinearLayout::vertical();

    l.add_child(build_dialog_detail(
        "Offset:",
        16,
        &format!("0x{:04x}", reg.offset()),
    ));
    l.add_child(build_dialog_detail(
        "Relative offset:",
        16,
        &format!("{}", reg.relative_offset()),
    ));
    let value = reg.value();

    if writable {
        // Registers are writable so we allow editing of the register value.
        let mut h = LinearLayout::horizontal();
        let mut label = SpannedString::new();
        label.append_styled(format!("{:>16} ", "Hex:"), theme::dialog_label());
        h.add_child(TextView::new(label));

        h.add_child(TextView::new("0x"));

        let hex_edit = NumberEditView::hex()
            .content(format!("{value:08x}"))
            .on_edit(edit_register)
            .max_content_width(8)
            .with_name(VIEW_REGISTERS_HEX_EDIT);
        h.add_child(hex_edit);
        l.add_child(h);

        let mut h = LinearLayout::horizontal();
        let mut label = SpannedString::new();
        label.append_styled(format!("{:>16} ", "Binary:"), theme::dialog_label());
        h.add_child(TextView::new(label));
        h.add_child(TextView::new("0b"));

        let bin_edit = NumberEditView::bin()
            .content(format!("{value:032b}"))
            .on_edit(edit_register)
            .max_content_width(8 * 4)
            .with_name(VIEW_REGISTERS_BIN_EDIT);
        h.add_child(bin_edit);
        l.add_child(h);
    } else {
        l.add_child(build_dialog_detail("Hex:", 16, &format!("0x{value:08x}")));

        let values: [u8; 4] = [
            (value & 0xff) as u8,
            ((value >> 8) & 0xff) as u8,
            ((value >> 16) & 0xff) as u8,
            ((value >> 24) & 0xff) as u8,
        ];

        let mut binary = String::new();
        binary.push_str(&format!("0b{:08b}", values[3]));
        binary.push_str(&format!(" {:08b}", values[2]));
        binary.push_str(&format!(" {:08b}", values[1]));
        binary.push_str(&format!(" {:08b}", values[0]));
        l.add_child(build_dialog_detail("Binary:", 16, &binary));
    }

    l.add_child(LinearLayout::vertical().with_name(VIEW_REGISTERS_FIELDS));

    let mut d = Dialog::around(l).title_position(HAlign::Left);
    update_dialog_title(&mut d, reg);

    // Add either one or two buttons so that the focus is on the "Close" button to allow the user
    // to dismiss the dialog by simply pressing enter.
    if writable {
        d.add_button("Update", move |s| {
            update_register(s);
            close_register(s, writable);
        });
        enable_update_button(&mut d, false);

        d.add_button("Close", move |s| close_register(s, writable));
        d.set_focus(DialogFocus::Button(1));
    } else {
        d.add_button("Close", move |s| close_register(s, writable));
        d.set_focus(DialogFocus::Button(0));
    }

    add_register_dialog(siv, d, Some(value), writable);
    populate_fields(siv, reg);
}

/// Adds the views that select which registers are shown.
fn add_register_selectors(content: &mut LinearLayout, device: &Device) {
    let mut spaces = SelectView::new()
        .popup()
        .on_submit(|s, space: &RegisterSpace| {
            populate_adapters(s);
            populate_targets(s);
            reading("registers", read_registers)(s);

            let adapters = space.has_adapters();
            let targets = *space == RegisterSpace::Sideband;

            // Enable/disable the other selectors depending on the config space.
            for (name, visible) in [("adapters_visible", adapters), ("targets_visible", targets)] {
                s.call_on_name(name, |v: &mut HideableView<ListView>| {
                    v.set_visible(visible);
                });
            }
        })
        .item("None", RegisterSpace::Config(ConfigSpace::Unknown))
        .item("Router", RegisterSpace::Config(ConfigSpace::Router))
        .item("Adapter", RegisterSpace::Config(ConfigSpace::Adapter))
        .item("Path", RegisterSpace::Config(ConfigSpace::Path))
        .item("Counters", RegisterSpace::Config(ConfigSpace::Counters));

    if device
        .adapters()
        .is_some_and(|a| a.iter().any(|a| a.has_sideband()))
    {
        spaces.add_item("Sideband", RegisterSpace::Sideband);
    }

    let adapters = SelectView::<u8>::new().popup().on_submit(|s, _| {
        populate_targets(s);
        reading("registers", read_registers)(s);
    });

    let targets = SelectView::<Option<u8>>::new()
        .popup()
        .on_submit(|s, _| reading("registers", read_registers)(s));

    content
        .add_child(ListView::new().child("Config space", spaces.with_name("spaces").max_width(15)));
    content.add_child(
        HideableView::new(
            ListView::new().child("Adapter", adapters.with_name("adapters").max_width(25)),
        )
        .hidden()
        .with_name("adapters_visible"),
    );
    content.add_child(
        HideableView::new(
            ListView::new().child("Target", targets.with_name("targets").max_width(15)),
        )
        .hidden()
        .with_name("targets_visible"),
    );
    content.add_child(DummyView);
}

fn build_registers(siv: &mut Cursive) {
    let is_retimer = {
        let devices: &SelectView<Device> = &siv.find_name(DEVICES).unwrap();
        devices
            .selection()
            .is_some_and(|d| d.kind() == Kind::Retimer)
    };
    if !is_retimer && !check_router(siv) {
        return;
    }

    let mut devices = siv.find_name::<SelectView<Device>>(DEVICES).unwrap();
    let index = devices.selected_id();
    if index.is_none() {
        return;
    }
    let device = devices.get_item_mut(index.unwrap()).unwrap().1;

    // There is nothing else to show for the retimers.
    if is_retimer
        && saved().is_some()
        && let Err(err) = retimer_sideband(device)
    {
        show_info(siv, &format!("Failed to read sideband registers: {err}"));
        return;
    }

    // Only allow writing if `CONFIG_USB4_DEBUGFS_WRITE=y` is set in the kernel configuration.
    let writable = !is_retimer && device.registers_writable();

    let commands = register_commands(writable);

    let mut content = LinearLayout::vertical();

    if !is_retimer {
        if let Err(err) = device.read_adapters() {
            show_info(siv, &format!("Device adapters read failed: {err}"));
            return;
        };
        add_register_selectors(&mut content, device);
    }

    let headers = TextView::new("").with_name("headers");

    let registers = scroll_list(
        SelectView::<ListedRegister>::new()
            .on_submit(move |s, r| view_listed_register(s, r, writable))
            .with_name(VIEW_REGISTERS),
    );

    let help = if is_retimer {
        "View sideband registers of the retimer"
    } else {
        "Access device configuration spaces"
    };

    set_footer(siv, &commands);

    let footer = footer_height(&commands);
    siv.add_layer(ThemedView::new(
        theme::dialog(),
        Layer::new(
            OnEventView::new(
                Dialog::new()
                    .content(content.child(headers).child(registers))
                    .button("Close", |s| {
                        close_dialog(s, DIALOG_REGISTERS);
                    })
                    .title(if is_retimer {
                        "Sideband registers"
                    } else {
                        "Registers"
                    })
                    .title_position(HAlign::Left)
                    .with_name(DIALOG_REGISTERS),
            )
            .on_event(Key::F1, move |s| {
                build_help(s, help, &commands);
            })
            .on_event(Key::F5, reading("registers", read_registers))
            .on_event(Key::F6, search_registers)
            .on_event('f', search_registers)
            .on_event(Key::F7, live(write_registers))
            .on_event('q', |s| {
                close_dialog(s, DIALOG_REGISTERS);
            })
            .on_event(Key::Esc, |s| {
                close_dialog(s, DIALOG_REGISTERS);
            }),
        )
        // Keep the size same when the configuration space changes.
        .full_height()
        .min_width(60)
        .wrap_with(|v| FitView::new(v, footer)),
    ));

    // Nothing to select first so show them right away.
    if is_retimer {
        drop(devices);
        read_registers(siv);
    }
}

fn adapter_tmu_is_enhanced(adapter: &Adapter) -> bool {
    if let Some(reg) = adapter.register_by_name("TMU_ADP_CS_8") {
        return reg.flag("EUDM");
    }
    false
}

fn adapter_tmu_is_unidirectional(adapter: &Adapter) -> bool {
    if let Some(reg) = adapter.register_by_name("TMU_ADP_CS_3") {
        return reg.flag("UDM");
    }
    false
}

fn read_tmu(siv: &mut Cursive) {
    let devices: &mut SelectView<Device> = &mut siv.find_name(DEVICES).unwrap();
    let index = devices.selected_id().unwrap();
    let device = devices.get_item_mut(index).unwrap().1;

    if let Err(err) = device.read_registers() {
        show_info(siv, &format!("Failed to read device TMU registers: {err}"));
        return;
    }

    if let Err(err) = device.read_adapters() {
        show_info(siv, &format!("Failed to read device adapters: {err}"));
        return;
    }

    // For device routers need to find the parent device too to be able to figure out the
    // unidirectional configuration.
    let parent = if device.is_device_router() {
        let parent = match saved() {
            Some(saved) => device.parent_from(saved.state.devices()).cloned(),
            None => device.parent(),
        };
        if let Some(mut parent) = parent {
            if let Err(err) = parent.read_registers() {
                show_info(siv, &format!("Failed to read parent device: {err}"));
                return;
            }
            if let Err(err) = parent.read_adapters() {
                show_info(
                    siv,
                    &format!("Failed to read parent device adapters: {err}"),
                );
                return;
            }
            Some(parent)
        } else {
            None
        }
    } else {
        None
    };

    siv.call_on_name(VIEW_TMU, |l: &mut LinearLayout| {
        l.clear();

        let reg = device.register_by_name("TMU_RTR_CS_0").unwrap();
        let ucap = reg.flag("UCAP");
        let enhanced = if let Some(usb4_version) = device.usb4_version() {
            usb4_version.major >= 2
        } else {
            false
        };

        let freq = reg.field("Freq Measurement Window");

        let reg = device.register_by_name("TMU_RTR_CS_3").unwrap();
        let rate = reg.field("TSPacketInterval");

        if device.is_device_router()
            && let Some(parent) = parent
            && let Some(adapter) = device.upstream_adapter()
            && let Some(upstream_adapter) = device.adapter(adapter)
        {
            let reg = parent.register_by_name("TMU_RTR_CS_3").unwrap();
            let parent_rate = reg.field("TSPacketInterval");
            if enhanced && adapter_tmu_is_enhanced(upstream_adapter) {
                l.add_child(build_dialog_detail(
                    "TMU mode:",
                    25,
                    "Enhanced uni-directional, MedRes",
                ));
            } else if ucap && adapter_tmu_is_unidirectional(upstream_adapter) {
                if parent_rate == 1000 {
                    l.add_child(build_dialog_detail(
                        "TMU mode:",
                        25,
                        "Uni-directional, LowRes",
                    ));
                } else if parent_rate == 16 {
                    l.add_child(build_dialog_detail(
                        "TMU mode:",
                        25,
                        "Uni-directional, HiFi",
                    ));
                }
            } else if rate > 0 {
                l.add_child(build_dialog_detail("TMU mode:", 25, "Bi-directional, HiFi"));
            } else {
                l.add_child(build_dialog_detail("TMU mode:", 25, "Off"));
            }
        }

        l.add_child(build_dialog_detail(
            "TSPacketInterval:",
            25,
            &format!("{rate} μs"),
        ));
        l.add_child(build_dialog_detail(
            "Freq measurement window:",
            25,
            &format!("{freq}"),
        ));

        let reg = device.register_by_name("TMU_RTR_CS_15").unwrap();

        let freq_avg = reg.field("FreqAvgConst");
        l.add_child(build_dialog_detail(
            "FreqAvgConst:",
            25,
            &format!("{freq_avg}"),
        ));

        let delay_avg = reg.field("DelayAvgConst");
        l.add_child(build_dialog_detail(
            "DelayAvgConst:",
            25,
            &format!("{delay_avg}"),
        ));

        let offset_avg = reg.field("OffsetAvgConst");
        l.add_child(build_dialog_detail(
            "OffsetAvgConst:",
            25,
            &format!("{offset_avg}"),
        ));

        let error_avg = reg.field("ErrorAvgConst");
        l.add_child(build_dialog_detail(
            "ErrorAvgConst:",
            25,
            &format!("{error_avg}"),
        ));

        if enhanced {
            let reg = device.register_by_name("TMU_RTR_CS_18").unwrap();
            let delta_avg = reg.field("DeltaAvgConst");

            l.add_child(build_dialog_detail(
                "DeltaAvgConst:",
                25,
                &format!("{delta_avg}"),
            ));
        }
    });
}

fn build_tmu(siv: &mut Cursive) {
    const COMMANDS: [Command; 3] = [
        Command {
            key: "q/ESC",
            desc: "Close",
            help: "Close the dialog",
            menu: true,
        },
        Command {
            key: "F1",
            desc: "Help",
            help: "Show this help",
            menu: true,
        },
        Command {
            key: "F5",
            desc: "Refresh",
            help: "Re-read TMU configuration from hardware",
            menu: true,
        },
    ];

    if !check_router(siv) {
        return;
    }

    siv.add_layer(ThemedView::new(
        theme::dialog(),
        Layer::new(
            OnEventView::new(
                Dialog::around(LinearLayout::vertical().with_name(VIEW_TMU))
                    .button("Close", |s| {
                        close_dialog(s, DIALOG_TMU);
                    })
                    .title("TMU")
                    .title_position(HAlign::Left)
                    .with_name(DIALOG_TMU),
            )
            .on_event(Key::F1, |s| {
                build_help(s, "Show router TMU configuration", &COMMANDS);
            })
            .on_event(Key::F5, reading("registers", read_tmu))
            .on_event('q', |s| {
                close_dialog(s, DIALOG_TMU);
            })
            .on_event(Key::Esc, |s| {
                close_dialog(s, DIALOG_TMU);
            }),
        ),
    ));

    read_tmu(siv);
    set_footer(siv, &COMMANDS);
}

fn trace_supported(siv: &mut Cursive) -> bool {
    if let Err(err) = trace::mount() {
        show_info(siv, &format!("Failed to mount tracefs: {err}"));
        return false;
    }

    if !trace::supported() {
        show_info(siv, "Kernel driver tracing is not supported");
        return false;
    }

    true
}

fn enable_trace(siv: &mut Cursive) {
    if !trace_supported(siv) {
        return;
    }

    if trace::enabled() {
        if let Err(err) = trace::disable() {
            show_info(siv, &format!("Failed to disable tracing: {err}"));
        } else {
            set_footer(siv, &MAIN_COMMANDS);
        }
    } else if let Err(err) = trace::enable() {
        show_info(siv, &format!("Failed to enable tracing: {err}"));
    } else {
        set_footer(siv, &MAIN_COMMANDS);
    }
}

fn fetch_device_registers(entry: &trace::Entry, device: &mut Device) -> io::Result<()> {
    match entry.cs() {
        Some(ConfigSpace::Adapter) => {
            device.read_registers_cached()?;
            device.read_adapters_cached()?;
        }

        Some(ConfigSpace::Path) => {
            if let Some(adapter_num) = entry.adapter_num() {
                device.read_registers_cached()?;
                device.read_adapters_cached()?;
                if let Some(adapter) = device.adapter_mut(adapter_num) {
                    adapter.read_paths_cached()?;
                }
            }
        }

        Some(ConfigSpace::Counters) => {
            if let Some(adapter_num) = entry.adapter_num() {
                device.read_registers_cached()?;
                device.read_adapters_cached()?;
                if let Some(adapter) = device.adapter_mut(adapter_num) {
                    adapter.read_counters()?;
                }
            }
        }

        Some(ConfigSpace::Router) => {
            device.read_registers_cached()?;
        }

        _ => {
            if (entry.pdf() == Pdf::HotPlugEvent || entry.event().is_some())
                && entry.adapter_num().is_some()
            {
                device.read_registers_cached()?;
                device.read_adapters_cached()?;
            }
        }
    }

    Ok(())
}

fn fetch_device_register(
    entry: &trace::Entry,
    device: &Device,
    offset: u16,
    value: u32,
) -> Option<Register> {
    // Use the register metadata to print the details if it is available.
    if let Some(register) = match entry.cs() {
        Some(ConfigSpace::Adapter) => {
            if let Some(adapter_num) = entry.adapter_num() {
                if let Some(adapter) = device.adapter(adapter_num) {
                    adapter.register_by_offset(offset)
                } else {
                    None
                }
            } else {
                None
            }
        }

        Some(ConfigSpace::Path) => {
            if let Some(adapter_num) = entry.adapter_num() {
                if let Some(adapter) = device.adapter(adapter_num) {
                    adapter.path_register_by_offset(offset)
                } else {
                    None
                }
            } else {
                None
            }
        }

        Some(ConfigSpace::Router) => device.register_by_offset(offset),

        _ => None,
    } {
        // Clone it so that we can fill in the value and use the field metadata too without
        // changing the actual contents.
        let mut register = register.clone();
        register.set_value(value);

        return Some(register);
    }

    None
}

fn trace_state(siv: &mut Cursive) -> &mut TraceState {
    &mut state(siv).trace
}

fn current_trace(siv: &mut Cursive) -> Arc<Trace> {
    trace_state(siv).trace.clone()
}

fn selected_record(siv: &mut Cursive) -> Option<usize> {
    siv.call_on_name(VIEW_ENTRIES, |entries: &mut SelectView<usize>| {
        entries.selection()
    })?
    .map(|index| *index)
}

fn shown_records(siv: &mut Cursive) -> Vec<usize> {
    let entries: &SelectView<usize> = &siv.find_name(VIEW_ENTRIES).unwrap();
    entries.iter().map(|(_, index)| *index).collect()
}

/// Selects the record and scrolls to it. Returns `false` if it is not in the list.
fn select_record(siv: &mut Cursive, index: usize) -> bool {
    let cb = {
        let entries: &mut SelectView<usize> = &mut siv.find_name(VIEW_ENTRIES).unwrap();
        let Some(row) = entries.iter().position(|(_, i)| *i == index) else {
            return false;
        };
        entries.set_selection(row)
    };
    cb(siv);
    // The list only scrolls to the selection when it gets an event or focus.
    let _ = siv.focus_name(VIEW_ENTRIES);
    true
}

/// Collects what is known about the routers at the given record.
fn trace_registers(trace: &Trace, index: usize) -> Registers {
    let mut registers = Registers::default();

    for record in trace.records.iter().take(index + 1) {
        if let Record::Control(entry) = record {
            registers.update(entry);
        }
    }

    registers
}

/// Tells what the register had before the write, if known.
/// Writes do not change the `read_only` bits.
fn append_previous(
    line: &mut SpannedString<Style>,
    value: u32,
    previous: Option<u32>,
    read_only: u32,
) {
    match previous {
        Some(previous) if (previous ^ value) & !read_only == 0 => line.append(" (unchanged)"),
        Some(previous) => line.append_styled(
            format!(" (was {previous:#010x})"),
            theme::register_changed(),
        ),
        None => (),
    }
}

const RECORD_COMMANDS: [Command; 5] = [
    Command {
        key: "q/ESC",
        desc: "Close",
        help: "Close the dialog",
        menu: true,
    },
    Command {
        key: "F1",
        desc: "Help",
        help: "Show this help",
        menu: true,
    },
    Command {
        key: "←/→",
        desc: "Prev/Next",
        help: "Previous or next trace entry",
        menu: true,
    },
    Command {
        key: "n/N",
        desc: "Match",
        help: "Next or previous match, or problem (!) if nothing is searched",
        menu: true,
    },
    Command {
        key: "p",
        desc: "Pair",
        help: "Jump between request and response, or posted and completed frame",
        menu: true,
    },
];

const TRACE_COMMANDS: [Command; 11] = [
    Command {
        key: "q/ESC",
        desc: "Close",
        help: "Close the dialog",
        menu: true,
    },
    Command {
        key: "↵/ENTER",
        desc: "View",
        help: "View details of the selected trace entry",
        menu: true,
    },
    Command {
        key: "F1",
        desc: "Help",
        help: "Show this help",
        menu: true,
    },
    Command {
        key: "F2",
        desc: "Clear",
        help: "Clear the trace buffer",
        menu: true,
    },
    Command {
        key: "F5",
        desc: "Refresh",
        help: "Re-read the trace buffer",
        menu: true,
    },
    Command {
        key: "F6",
        desc: "Jump",
        help: "Jump to given timestamp",
        menu: true,
    },
    Command {
        key: "F7",
        desc: "Filter",
        help: "Select what is shown",
        menu: true,
    },
    Command {
        key: "F8",
        desc: "Save",
        help: "Save everything as HTML page, regardless of the filter",
        menu: true,
    },
    Command {
        key: "/",
        desc: "Search",
        help: "Search the rows and the register names",
        menu: true,
    },
    Command {
        key: "n/N",
        desc: "Next",
        help: "Next or previous match, or problem (!) if nothing is searched",
        menu: true,
    },
    Command {
        key: "p",
        desc: "Pair",
        help: "Jump between request and response, or posted and completed frame",
        menu: true,
    },
];

fn close_record(siv: &mut Cursive) {
    siv.pop_layer();
    set_footer(siv, &TRACE_COMMANDS);
}

/// Moves the selection in the trace and shows details of the new entry instead.
fn change_record(siv: &mut Cursive, select: impl Fn(&mut Cursive)) {
    let previous = selected_record(siv);
    select(siv);

    if let Some(index) = selected_record(siv)
        && Some(index) != previous
    {
        close_record(siv);
        view_record(siv, &index);
    }
}

fn select_next(siv: &mut Cursive, forward: bool) {
    let next = siv.call_on_name(VIEW_ENTRIES, |entries: &mut SelectView<usize>| {
        let selected = entries.selected_id()?;
        let row = if forward {
            selected + 1
        } else {
            selected.checked_sub(1)?
        };
        entries.get_item(row).map(|(_, index)| *index)
    });

    if let Some(index) = next.flatten() {
        select_record(siv, index);
    }
}

fn add_record_dialog(siv: &mut Cursive, dialog: Dialog) {
    siv.add_layer(ThemedView::new(
        theme::dialog(),
        Layer::new(
            scroll_keys(OnEventView::new(
                dialog
                    .button("Close", close_record)
                    .title_position(HAlign::Left),
            ))
            .on_event(Key::F1, |s| {
                build_help(s, "View details of the trace entry", &RECORD_COMMANDS);
            })
            .on_event(Key::Left, |s| change_record(s, |s| select_next(s, false)))
            .on_event(Key::Right, |s| change_record(s, |s| select_next(s, true)))
            .on_event('n', |s| change_record(s, |s| find_record(s, true)))
            .on_event('N', |s| change_record(s, |s| find_record(s, false)))
            .on_event('p', |s| change_record(s, jump_pair))
            .on_event('q', close_record)
            .on_event(Key::Esc, close_record),
        ),
    ));

    set_footer(siv, &RECORD_COMMANDS);
}

fn view_packet(siv: &mut Cursive, trace: &Trace, index: usize, entry: &Entry) {
    let devices: &mut SelectView<Device> = &mut siv.find_name(DEVICES).unwrap();

    let mut device = devices
        .iter_mut()
        .find(|(_, d)| {
            d.is_router() && d.domain_index() == entry.domain_index() && d.route() == entry.route()
        })
        .map(|(_, d)| d);

    if let Some(ref mut device) = device {
        // Don't really care if this fails, it is just additional non-essential information.
        let _ = fetch_device_registers(entry, device);
    }

    // The router can be gone already so check what the trace says about it as well.
    let registers = trace_registers(trace, index);

    let mut header = LinearLayout::horizontal();

    let mut left = LinearLayout::vertical();
    left.add_child(build_dialog_detail("CPU:", 14, &entry.cpu().to_string()));
    left.add_child(build_dialog_detail("Task:", 14, entry.task()));
    left.add_child(build_dialog_detail("PID:", 14, &entry.pid().to_string()));
    left.add_child(build_dialog_detail("Function:", 14, entry.function()));
    left.add_child(build_dialog_detail("Size:", 14, &entry.size().to_string()));

    let mut line = SpannedString::new();
    line.append_styled(format!("{:>14} ", "Dropped:"), theme::dialog_label());
    if entry.dropped() {
        line.append_styled("Yes", theme::trace_dropped());
    } else {
        line.append("No");
    }
    left.add_child(TextView::new(line));

    header.add_child(left);

    header.add_child(DummyView);

    let mut right = LinearLayout::vertical();
    let mut pdf = entry.pdf().to_string();
    if let Some(num) = entry.pdf().to_num() {
        pdf = format!("{num} / {pdf}");
    }
    right.add_child(build_dialog_detail("PDF:", 14, &pdf));
    if let Some(cs) = entry.cs() {
        right.add_child(build_dialog_detail("Config space:", 14, &cs.to_string()));
    }
    right.add_child(build_dialog_detail(
        "Domain:",
        14,
        &entry.domain_index().to_string(),
    ));
    right.add_child(build_dialog_detail(
        "Route:",
        14,
        &format!("{:x}", entry.route()),
    ));

    if let Some(adapter_num) = entry.adapter_num() {
        let mut adapter_details = format!("{adapter_num}");
        if let Some(kind) = device
            .as_ref()
            .and_then(|device| device.adapter(adapter_num))
            .map(|adapter| adapter.kind())
            .or_else(|| registers.adapter_type(entry, adapter_num))
        {
            adapter_details.push_str(&format!(" / {kind}"));
        }
        right.add_child(build_dialog_detail("Adapter:", 14, &adapter_details));
    }

    header.add_child(right);

    let mut data = LinearLayout::vertical();

    if let Some(packet) = entry.packet() {
        let mut data_address = packet.data_address().unwrap_or(0);
        let data_start = packet.data_start().unwrap_or(0);

        for (i, f) in packet
            .fields()
            .iter()
            .enumerate()
            .map(|(i, f)| (i as u16, f))
        {
            let mut line = SpannedString::new();

            line.append(format!("0x{i:02x}"));
            // Add the offset inside packet if known.
            if packet.data().is_some() && i >= data_start {
                line.append("/");
                line.append_styled(format!("{data_address:04x} "), theme::field_offset());
            } else {
                line.append("      ");
            }

            let d = f.value();

            line.append(format!("0x{d:08x} "));

            line.append(format!("0b{:08b}", (d >> 24) & 0xff));
            line.append(format!(" {:08b}", (d >> 16) & 0xff));
            line.append(format!(" {:08b}", (d >> 8) & 0xff));
            line.append(format!(" {:08b} ", d & 0xff));

            line.append(util::bytes_to_ascii(&d.to_be_bytes()));
            line.append(" ");

            let mut previous = None;
            if packet.data().is_some() && i >= data_start {
                previous = registers.previous(data_address).map(|p| p.value());
                if let Some(reg) = device
                    .as_ref()
                    .and_then(|device| fetch_device_register(entry, device, data_address, d))
                    .or_else(|| registers.register(entry, data_address, d))
                {
                    if let Some(name) = reg.name() {
                        line.append(name);
                    }
                    let read_only = match trace::is_usb4(entry, device.as_deref(), &registers) {
                        // Some of the registers are different.
                        Some(false) => 0,
                        _ => reg.access().read_only(),
                    };
                    append_previous(&mut line, d, previous, read_only);

                    data.add_child(TextView::new(line));

                    let previous = previous.map(|previous| {
                        let mut reg = reg.clone();
                        reg.set_value(previous & !read_only | d & read_only);
                        reg
                    });

                    if let Some(bitfields) = reg.fields() {
                        for bf in bitfields {
                            data.add_child(build_field_detail(
                                &reg,
                                bf,
                                previous.as_ref().map(|p| p as &dyn BitFields<u32>),
                            ));
                        }
                    }

                    data_address += 1;
                    continue;
                }

                data_address += 1;
            }

            if let Some(name) = f.name() {
                line.append(name);
            }
            append_previous(&mut line, d, previous, 0);

            data.add_child(TextView::new(line));

            if let Some(bitfields) = f.fields() {
                for bf in bitfields {
                    data.add_child(build_field_detail(f, bf, None));
                }
            }
        }
    }

    // Put this first because it tells what the packet is for.
    let mut details = LinearLayout::vertical();
    if let Some(access) = trace.access(index) {
        let label = if access.is_operation {
            "Operation:"
        } else {
            "Sideband:"
        };
        let mut line = SpannedString::new();
        line.append_styled(format!("{label:>14} "), theme::dialog_label());
        if access.is_problem {
            line.append_styled(&access.description, theme::trace_dropped());
        } else {
            line.append(&access.description);
        }
        details.add_child(TextView::new(line));

        for field in &access.fields {
            let bits = field
                .bits
                .map(|(start, end)| format!("[{start:02}:{end:02}] "))
                .unwrap_or_default();
            let mut line = SpannedString::new();
            line.append(format!("{:15}{bits}{:>10} {}", "", field.value, field.name));
            if let Some(name) = &field.value_name {
                line.append(format!(" → {name}"));
            }
            details.add_child(TextView::new(line));
        }
    }

    let title = format!(
        "Packet @{}.{:06} ",
        entry.timestamp().tv_sec(),
        entry.timestamp().tv_usec()
    );

    add_record_dialog(
        siv,
        Dialog::around(
            LinearLayout::vertical()
                .child(header)
                .child(build_analysis(trace, index))
                .child(scroll_view(details).max_height(8))
                .child(DummyView)
                .child(
                    Panel::new(scroll_view(data).max_height(15))
                        .title("Fields")
                        .title_position(HAlign::Left),
                ),
        )
        .title(title),
    );
}

/// Tells about the problem and the other half of the record, if any.
fn build_analysis(trace: &Trace, index: usize) -> impl View {
    let mut layout = LinearLayout::vertical();

    if let Some(problem) = trace.analysis.problem(index) {
        let mut line = SpannedString::new();
        line.append_styled(format!("{:>14} ", "Problem:"), theme::dialog_label());
        line.append_styled(problem, theme::trace_dropped());
        layout.add_child(TextView::new(line));
    }

    if let Some(pair) = trace.analysis.pair(index) {
        let is_ring = matches!(trace.records[index], Record::Ring(_));
        let (label, when) = match (is_ring, pair > index) {
            (false, true) => ("Response:", "later"),
            (false, false) => ("Request:", "earlier"),
            (true, true) => ("Completed:", "later"),
            (true, false) => ("Posted:", "earlier"),
        };
        let elapsed = *trace.records[index.max(pair)].timestamp()
            - *trace.records[index.min(pair)].timestamp();
        let us = elapsed.num_microseconds();
        let elapsed = if us < 1000 {
            format!("{us} µs {when}")
        } else {
            format!("{} {when}", util::format_elapsed(us))
        };
        layout.add_child(build_dialog_detail(label, 14, &elapsed));
    }

    layout
}

fn view_text(siv: &mut Cursive, title: &str, timestamp: &TimeVal, header: impl View, text: &str) {
    let title = format!(
        "{title} @{}.{:06} ",
        timestamp.tv_sec(),
        timestamp.tv_usec()
    );
    let text: Vec<_> = text.lines().map(printable).collect();

    add_record_dialog(
        siv,
        Dialog::around(
            LinearLayout::vertical()
                .child(header)
                .child(DummyView)
                .child(
                    Panel::new(scroll_view(TextView::new(text.join("\n"))).max_height(15))
                        .title("Message")
                        .title_position(HAlign::Left),
                ),
        )
        .title(title),
    );
}

fn view_message(siv: &mut Cursive, trace: &Trace, index: usize, message: &Message) {
    const LEVELS: [&str; 8] = [
        "Emergency",
        "Alert",
        "Critical",
        "Error",
        "Warning",
        "Notice",
        "Info",
        "Debug",
    ];
    let level = message
        .level()
        .and_then(|level| LEVELS.get(level as usize))
        .unwrap_or(&"Unknown");

    view_text(
        siv,
        "Kernel log",
        message.timestamp(),
        LinearLayout::vertical()
            .child(build_dialog_detail("Level:", 14, level))
            .child(build_analysis(trace, index)),
        message.text(),
    );
}

fn view_other(siv: &mut Cursive, entry: &OtherEntry) {
    let mut header = LinearLayout::vertical();
    header.add_child(build_dialog_detail("CPU:", 14, &entry.cpu().to_string()));
    header.add_child(build_dialog_detail("Task:", 14, entry.task()));
    header.add_child(build_dialog_detail("PID:", 14, &entry.pid().to_string()));
    header.add_child(build_dialog_detail("Function:", 14, entry.function()));

    view_text(siv, "Event", entry.timestamp(), header, entry.message());
}

fn view_ring(siv: &mut Cursive, trace: &Trace, index: usize, entry: &RingEntry) {
    let mut left = LinearLayout::vertical();
    left.add_child(build_dialog_detail("CPU:", 14, &entry.cpu().to_string()));
    left.add_child(build_dialog_detail("Task:", 14, entry.task()));
    left.add_child(build_dialog_detail("PID:", 14, &entry.pid().to_string()));
    left.add_child(build_dialog_detail("Function:", 14, entry.function()));
    left.add_child(build_dialog_detail(
        "Domain:",
        14,
        &entry.domain_index().to_string(),
    ));
    left.add_child(build_dialog_detail(
        "Ring:",
        14,
        &format!("{} {}", entry.direction(), entry.hop()),
    ));

    let mut right = LinearLayout::vertical();
    let mut detail = |label: &str, value: String| {
        right.add_child(build_dialog_detail(label, 14, &value));
    };

    match entry.event() {
        RingEvent::Start {
            size,
            e2e_tx_hop,
            sof_mask,
            eof_mask,
            ..
        } => {
            detail("Size:", format!("{size} descriptors"));
            detail("E2E HopID:", e2e_tx_hop.to_string());
            detail("SOF mask:", format!("{sof_mask:#x}"));
            detail("EOF mask:", format!("{eof_mask:#x}"));
        }
        RingEvent::Stop {
            head,
            tail,
            hw_index,
        } => {
            detail("Head:", head.to_string());
            detail("Tail:", tail.to_string());
            detail("Hardware:", hw_index.to_string());
        }
        RingEvent::Notify { head, tail } | RingEvent::Interrupt { head, tail } => {
            detail("Head:", head.to_string());
            detail("Tail:", tail.to_string());
        }
        RingEvent::Post(frame) | RingEvent::Complete(frame) => {
            detail("Descriptor:", frame.desc.to_string());
            detail("Address:", format!("{:#x}", frame.addr));
            if frame.size > 0 {
                detail("Size:", format!("{} bytes", frame.size));
                detail("SOF:", frame.sof.to_string());
                detail("EOF:", frame.eof.to_string());
            }
        }
    }

    let flags = entry.flag_names();
    if !flags.is_empty() {
        detail("Flags:", flags.join(" | "));
    }

    let title = format!(
        "Ring @{}.{:06} ",
        entry.timestamp().tv_sec(),
        entry.timestamp().tv_usec()
    );

    add_record_dialog(
        siv,
        Dialog::around(
            LinearLayout::vertical()
                .child(
                    LinearLayout::horizontal()
                        .child(left)
                        .child(DummyView)
                        .child(right),
                )
                .child(build_analysis(trace, index)),
        )
        .title(title),
    );
}

fn view_record(siv: &mut Cursive, index: &usize) {
    let trace = current_trace(siv);

    match &trace.records[*index] {
        Record::Control(entry) => view_packet(siv, &trace, *index, entry),
        Record::Ring(entry) => view_ring(siv, &trace, *index, entry),
        Record::Other(entry) => view_other(siv, entry),
        Record::Log(message) => view_message(siv, &trace, *index, message),
    }
}

fn jump_pair(siv: &mut Cursive) {
    if let Some(index) = selected_record(siv)
        && let Some(pair) = current_trace(siv).analysis.pair(index)
        && !select_record(siv, pair)
    {
        show_info(siv, "The other half is hidden by the filter");
    }
}

fn show_info(siv: &mut Cursive, text: &str) {
    siv.add_layer(ThemedView::new(
        theme::dialog(),
        Layer::new(
            // Without these the whole program exits.
            OnEventView::new(Dialog::info(text))
                .on_event('q', |s| {
                    s.pop_layer();
                })
                .on_event(Key::Esc, |s| {
                    s.pop_layer();
                }),
        ),
    ));
}

// Devices can put anything to their names so do not let that mess up the terminal.
fn printable(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn printable_lines(lines: &[String]) -> String {
    let lines: Vec<_> = lines.iter().map(|line| printable(line)).collect();
    lines.join("\n")
}

fn trace_record(record: &Record, problem: bool) -> SpannedString<Style> {
    let mut line = trace_mark(problem);

    let (function, text, style) = match record {
        Record::Control(entry) => return trace_entry(entry, problem),
        Record::Ring(entry) => return trace_ring(entry, problem),
        Record::Other(entry) => (entry.function(), entry.message(), Style::default()),
        Record::Log(message) => (
            "log",
            message.text(),
            match message.level() {
                Some(..=3) => theme::trace_log_error(),
                _ => theme::trace_log(),
            },
        ),
    };

    line.append(trace_timestamp(record.timestamp()));
    line.append(format!("{function:8} "));
    line.append_styled(printable(text), style);

    line
}

fn trace_timestamp(timestamp: &TimeVal) -> SpannedString<Style> {
    SpannedString::styled(
        format!("{:6}.{:06} ", timestamp.tv_sec(), timestamp.tv_usec()),
        theme::trace_timestamp(),
    )
}

fn trace_ring(entry: &RingEntry, problem: bool) -> SpannedString<Style> {
    let mut line = trace_mark(problem);

    // Use the same columns as the control packets, the ring takes place of the route.
    line.append(trace_timestamp(entry.timestamp()));
    line.append(format!(
        "{:34} {:<6} {:<10} ",
        entry.function(),
        entry.domain_index(),
        format!("{} {}", entry.direction(), entry.hop()),
    ));

    match entry.event() {
        RingEvent::Start { size, .. } => line.append(format!("size {size}")),
        RingEvent::Stop {
            head,
            tail,
            hw_index,
        } => line.append(format!("head {head} tail {tail} hw {hw_index}")),
        RingEvent::Notify { head, tail } | RingEvent::Interrupt { head, tail } => {
            line.append(format!("head {head} tail {tail}"))
        }
        RingEvent::Post(frame) | RingEvent::Complete(frame) => {
            line.append(format!("#{}", frame.desc));
            if frame.size > 0 {
                line.append(format!(" {} bytes", frame.size));
            }
        }
    }

    // Only the errors are interesting here, the rest are in the details.
    for flag in entry.error_names() {
        line.append(" ");
        line.append_styled(flag, theme::trace_dropped());
    }

    line
}

fn trace_mark(problem: bool) -> SpannedString<Style> {
    let mut mark = SpannedString::new();

    if problem {
        mark.append_styled("!", theme::trace_dropped());
    } else {
        mark.append(" ");
    }

    mark
}

fn trace_entry(entry: &Entry, problem: bool) -> SpannedString<Style> {
    let mut line = trace_mark(problem);

    line.append(trace_timestamp(entry.timestamp()));
    line.append(format!("{:8} ", entry.function()));
    let mut pdf = entry.pdf().to_string();
    match entry.pdf() {
        Pdf::ReadRequest | Pdf::WriteRequest | Pdf::ReadResponse | Pdf::WriteResponse => {
            pdf.push_str(" / ");
            pdf.push_str(&entry.cs().unwrap().to_string());
        }

        _ => (),
    }
    line.append_styled(format!("{pdf:25} "), theme::trace_packet(entry.pdf()));
    line.append(format!("{:<6} ", entry.domain_index()));
    line.append(format!("{:<10x} ", entry.route()));

    if let Some(adapter_num) = entry.adapter_num() {
        line.append(format!("{adapter_num:<2} "));
    }

    line
}

/// Adds the kernel log to the trace.
fn merge_log(records: &mut Vec<Record>, messages: &[Message]) {
    records.extend(messages.iter().cloned().map(Record::Log));
    // This is stable so entries with the same timestamp stay in order.
    records.sort_by_key(|r| *r.timestamp());
}

fn read_entries(siv: &mut Cursive) {
    let mut records = Vec::new();
    let mut written = None;

    if let Some(saved) = saved() {
        if let Some(mut trace_buf) = saved.state.trace() {
            records.extend(trace_buf.records());
            written = trace_buf.written();
        }
        merge_log(&mut records, saved.state.dmesg().unwrap_or_default());
    } else if let Ok(mut trace_buf) = trace::live_buffer() {
        records.extend(trace_buf.records());
        written = trace_buf.written();

        if !records.is_empty() {
            merge_log(&mut records, &kmsg::live().unwrap_or_default());
        }
    }

    set_records(siv, records, written);
}

/// Finds the sideband accesses and router operations. They are decoded from several control packets.
fn trace_accesses(siv: &mut Cursive, records: &[Record]) -> Vec<TraceAccess> {
    let Ok(operations) = Operations::new() else {
        return Vec::new();
    };
    let devices: &mut SelectView<Device> = &mut siv.find_name(DEVICES).unwrap();
    let mut sideband_decoder = SidebandDecoder::default();
    let mut operation_decoder = RouterOperationDecoder::default();
    let mut registers = Registers::default();
    let mut packets = Vec::new();
    let mut sideband = Vec::new();
    let mut router_operations = Vec::new();

    for (index, record) in records.iter().enumerate() {
        let Record::Control(entry) = record else {
            continue;
        };
        // Reading the registers takes time so this only helps if they were read already.
        let device = devices.iter().map(|(_, d)| d).find(|d| {
            d.is_router() && d.domain_index() == entry.domain_index() && d.route() == entry.route()
        });
        registers.update(entry);
        packets.push(index);
        sideband.extend(sideband_decoder.update(entry, device, &registers));
        router_operations.extend(operation_decoder.update(entry, device, &registers));
    }
    sideband.extend(sideband_decoder.finish());
    router_operations.extend(operation_decoder.finish());

    sideband
        .iter()
        .map(|access| TraceAccess::from_sideband(access, &operations, &packets))
        .chain(
            router_operations
                .iter()
                .map(|operation| TraceAccess::from_operation(operation, &packets)),
        )
        .collect()
}

fn set_records(siv: &mut Cursive, records: Vec<Record>, written: Option<(u64, u64)>) {
    let mut analysis = Analysis::new(&records);
    {
        let devices: &mut SelectView<Device> = &mut siv.find_name(DEVICES).unwrap();
        analysis.check_access(&records, devices.iter_mut().map(|(_, d)| d));
        analysis.check_operations(&records, devices.iter().map(|(_, d)| d));
    }

    let accesses = trace_accesses(siv, &records);
    let access_index = accesses
        .iter()
        .enumerate()
        .flat_map(|(i, access)| access.records.iter().map(move |record| (*record, i)))
        .collect();
    // The kernel log typically starts from boot, long before the trace.
    let first = records
        .iter()
        .position(|r| !matches!(r, Record::Log(_)))
        .unwrap_or(0);

    trace_state(siv).trace = Arc::new(Trace {
        analysis,
        accesses,
        access_index,
        records,
        written,
        names: OnceLock::new(),
    });
    update_entries(siv, first);

    // The list scrolls only as much as is needed, so come from the end to have the selected one at
    // the top. This needs to know the size of the list.
    let size = siv.screen_size();
    siv.screen_mut().layout(size);
    if let Some(selected) = selected_record(siv)
        && let Some(last) = shown_records(siv).last()
    {
        select_record(siv, *last);
        select_record(siv, selected);
    }
}

/// Fills in the list and selects the given record, or the next one if it is not shown.
fn update_entries(siv: &mut Cursive, selected: usize) {
    let trace = current_trace(siv);
    let filter = trace_state(siv).filter.clone();
    let shown: Vec<_> = (0..trace.records.len())
        .filter(|index| filter.matches(&trace, *index))
        .collect();

    siv.call_on_name(VIEW_ENTRIES, |entries: &mut SelectView<usize>| {
        entries.clear();
        for index in &shown {
            let problem = trace.is_problem(*index);
            let mut line = trace_record(&trace.records[*index], problem);
            if let Some(access) = trace.access_end(*index) {
                line.append(format!("▸ {}", access.description));
            }
            entries.add_item(line, *index);
        }
    });

    siv.call_on_name(DIALOG_TRACE, |dialog: &mut Dialog| {
        let mut title = SpannedString::new();
        title.append("Trace");
        if saved().is_none() && trace::enabled() {
            title.append(" ");
            title.append_styled("●", theme::dialog_indicator());
        }
        if filter != TraceFilter::default() {
            title.append(format!(
                " ({} of {} shown)",
                shown.len(),
                trace.records.len()
            ));
        }
        dialog.set_title(title);
    });

    let row = shown.partition_point(|index| *index < selected);
    if let Some(index) = shown.get(row).or(shown.last()) {
        select_record(siv, *index);
    }
}

fn clear_trace(siv: &mut Cursive) {
    if trace::clear().is_ok() {
        set_records(siv, Vec::new(), None);
    }
}

fn jump_trace(siv: &mut Cursive) {
    siv.add_layer(ThemedView::new(
        theme::dialog(),
        Layer::new(
            OnEventView::new(
                Dialog::new()
                    .title("Jump to timestamp")
                    .content(EditView::new().with_name("timestamp").fixed_width(20))
                    .button("Jump", |s| {
                        if let Some(timestamp) =
                            s.call_on_name("timestamp", |ev: &mut EditView| ev.get_content())
                        {
                            let trace = current_trace(s);
                            let index = shown_records(s).into_iter().find(|index| {
                                let when = trace.records[*index].timestamp();
                                format!("{}.{:06}", when.tv_sec(), when.tv_usec())
                                    .starts_with(&*timestamp)
                            });

                            s.pop_layer();
                            if let Some(index) = index {
                                select_record(s, index);
                            }
                        }
                    })
                    .button("Cancel", |s| {
                        s.pop_layer();
                    }),
            )
            .on_event(Key::Esc, |s| {
                s.pop_layer();
            }),
        ),
    ));
}

/// Lists the routers of `domain`, or all of them if it is [`None`].
fn fill_routes(
    routes: &mut SelectView<Option<Route>>,
    known: &BTreeSet<Route>,
    domain: Option<u32>,
    selected: Option<Route>,
) {
    routes.clear();
    routes.add_item("All", None);
    for route in known.iter().filter(|(d, _)| domain.is_none_or(|n| n == *d)) {
        routes.add_item(
            format!("Domain {} Route {:x}", route.0, route.1),
            Some(*route),
        );
        if selected == Some(*route) {
            routes.set_selection(routes.len() - 1);
        }
    }
}

fn filter_trace(siv: &mut Cursive) {
    let trace = current_trace(siv);
    let filter = trace_state(siv).filter.clone();

    let checkbox =
        |checked: bool, name: &str| Checkbox::new().with_checked(checked).with_name(name);

    let mut known: BTreeSet<Route> = trace
        .records
        .iter()
        .filter_map(|record| match record {
            Record::Control(entry) => Some((entry.domain_index(), entry.route())),
            _ => None,
        })
        .collect();
    // The filter stays when the trace is read again.
    known.extend(filter.route);

    let mut domains = SelectView::<Option<u32>>::new().popup();
    domains.add_item("All", None);
    let known_domains: BTreeSet<_> = known
        .iter()
        .map(|(domain, _)| *domain)
        .chain(trace.records.iter().filter_map(|record| match record {
            Record::Ring(entry) => Some(entry.domain_index()),
            _ => None,
        }))
        .chain(filter.domain)
        .collect();
    for domain in &known_domains {
        domains.add_item(format!("Domain {domain}"), Some(*domain));
    }
    let selected = filter
        .domain
        .and_then(|domain| known_domains.iter().position(|d| *d == domain))
        .map_or(0, |i| i + 1);

    let mut routes = SelectView::new().popup();
    fill_routes(&mut routes, &known, filter.domain, filter.route);

    let domains = domains
        .selected(selected)
        .on_submit(move |s, domain| {
            s.call_on_name(
                VIEW_FILTER_ROUTE,
                |routes: &mut SelectView<Option<Route>>| {
                    let selected = routes.selection().and_then(|route| *route);
                    fill_routes(routes, &known, *domain, selected);
                },
            );
        })
        .with_name(VIEW_FILTER_DOMAIN);
    let routes = routes.with_name(VIEW_FILTER_ROUTE);

    let list = ListView::new()
        .child("Kernel log", checkbox(filter.log, VIEW_FILTER_LOG))
        .child(
            "Control packets",
            checkbox(filter.control, VIEW_FILTER_CONTROL),
        )
        .child("DMA rings", checkbox(filter.ring, VIEW_FILTER_RING))
        .child("Other events", checkbox(filter.other, VIEW_FILTER_OTHER))
        .delimiter()
        .child("Domain", domains)
        .child("Control packets of", routes)
        .child(
            "Only problems",
            checkbox(filter.problems, VIEW_FILTER_PROBLEMS),
        )
        .child(
            "Only sideband",
            checkbox(filter.sideband, VIEW_FILTER_SIDEBAND),
        )
        .child(
            "Only router operations",
            checkbox(filter.operations, VIEW_FILTER_OPERATIONS),
        );

    siv.add_layer(ThemedView::new(
        theme::dialog(),
        Layer::new(
            OnEventView::new(
                Dialog::new()
                    .title("Filter")
                    .content(list)
                    .button("Apply", |s| {
                        let mut checked =
                            |name| s.call_on_name(name, |c: &mut Checkbox| c.is_checked());
                        let filter = TraceFilter {
                            log: checked(VIEW_FILTER_LOG).unwrap(),
                            control: checked(VIEW_FILTER_CONTROL).unwrap(),
                            ring: checked(VIEW_FILTER_RING).unwrap(),
                            other: checked(VIEW_FILTER_OTHER).unwrap(),
                            problems: checked(VIEW_FILTER_PROBLEMS).unwrap(),
                            sideband: checked(VIEW_FILTER_SIDEBAND).unwrap(),
                            operations: checked(VIEW_FILTER_OPERATIONS).unwrap(),
                            domain: s
                                .call_on_name(
                                    VIEW_FILTER_DOMAIN,
                                    |domains: &mut SelectView<Option<u32>>| domains.selection(),
                                )
                                .unwrap()
                                .and_then(|domain| *domain),
                            route: s
                                .call_on_name(
                                    VIEW_FILTER_ROUTE,
                                    |routes: &mut SelectView<Option<Route>>| routes.selection(),
                                )
                                .unwrap()
                                .and_then(|route| *route),
                        };
                        s.pop_layer();
                        apply_filter(s, filter);
                    })
                    .button("Reset", |s| {
                        s.pop_layer();
                        apply_filter(s, TraceFilter::default());
                    })
                    .button("Cancel", |s| {
                        s.pop_layer();
                    }),
            )
            .on_event(Key::Esc, |s| {
                s.pop_layer();
            }),
        ),
    ));
}

fn apply_filter(siv: &mut Cursive, filter: TraceFilter) {
    let selected = selected_record(siv).unwrap_or(0);

    trace_state(siv).filter = filter;
    update_entries(siv, selected);
}

fn register_names(siv: &mut Cursive, trace: &Trace) -> Vec<String> {
    let devices: &mut SelectView<Device> = &mut siv.find_name(DEVICES).unwrap();
    let mut registers = Registers::default();

    trace
        .records
        .iter()
        .map(|record| {
            let Record::Control(entry) = record else {
                return String::new();
            };
            registers.update(entry);

            let Some(packet) = entry.packet() else {
                return String::new();
            };
            let (Some(address), Some(data)) = (packet.data_address(), packet.data()) else {
                return String::new();
            };

            let mut device = devices
                .iter_mut()
                .find(|(_, d)| {
                    d.is_router()
                        && d.domain_index() == entry.domain_index()
                        && d.route() == entry.route()
                })
                .map(|(_, d)| d);
            // Counters do not have names and they are not cached.
            if let Some(ref mut device) = device
                && entry.cs() != Some(ConfigSpace::Counters)
            {
                let _ = fetch_device_registers(entry, device);
            }

            let mut names = String::new();
            for (address, value) in (address..).zip(data) {
                if let Some(register) = device
                    .as_ref()
                    .and_then(|device| fetch_device_register(entry, device, address, *value))
                    .or_else(|| registers.register(entry, address, *value))
                    && let Some(name) = register.name()
                {
                    names.push_str(&name.to_lowercase());
                    names.push(' ');
                }
            }
            names
        })
        .collect()
}

/// Selects next or previous row that matches the search, or has a problem if there is no search.
fn find_record(siv: &mut Cursive, forward: bool) {
    let trace = current_trace(siv);
    let search = trace_state(siv).search.to_lowercase();
    if !search.is_empty() && trace.names.get().is_none() {
        let _ = trace.names.set(register_names(siv, &trace));
    }

    let found = siv.call_on_name(VIEW_ENTRIES, |entries: &mut SelectView<usize>| {
        let count = entries.len();
        let selected = entries.selected_id()?;

        (1..=count)
            .map(|i| {
                if forward {
                    (selected + i) % count
                } else {
                    (selected + count - i) % count
                }
            })
            .filter_map(|row| entries.get_item(row))
            .find(|(text, index)| {
                if search.is_empty() {
                    trace.is_problem(**index)
                } else {
                    text.to_lowercase().contains(&search)
                        || trace
                            .names
                            .get()
                            .is_some_and(|names| names[**index].contains(&search))
                }
            })
            .map(|(_, index)| *index)
    });

    if let Some(index) = found.flatten() {
        select_record(siv, index);
    } else if search.is_empty() {
        show_info(siv, "No problems found");
    } else {
        show_info(siv, &format!("Not found: {search}"));
    }
}

fn search_trace(siv: &mut Cursive) {
    fn search(siv: &mut Cursive, text: &str) {
        siv.pop_layer();
        trace_state(siv).search = text.to_string();
        if !text.is_empty() {
            find_record(siv, true);
        }
    }

    let previous = trace_state(siv).search.clone();

    siv.add_layer(ThemedView::new(
        theme::dialog(),
        Layer::new(
            OnEventView::new(
                Dialog::new()
                    .title("Search")
                    .content(
                        EditView::new()
                            .content(previous)
                            .on_submit(search)
                            .with_name("search")
                            .fixed_width(30),
                    )
                    .button("Search", |s| {
                        if let Some(text) =
                            s.call_on_name("search", |ev: &mut EditView| ev.get_content())
                        {
                            search(s, &text);
                        }
                    })
                    .button("Cancel", |s| {
                        s.pop_layer();
                    }),
            )
            .on_event(Key::Esc, |s| {
                s.pop_layer();
            }),
        ),
    ));
}

fn build_save_dialog(
    siv: &mut Cursive,
    title: &str,
    name: String,
    options: impl View,
    save: fn(&mut Cursive, &str),
) {
    siv.add_layer(ThemedView::new(
        theme::dialog(),
        Layer::new(
            OnEventView::new(
                Dialog::new()
                    .title(title)
                    .content(
                        LinearLayout::vertical()
                            .child(
                                EditView::new()
                                    .content(name)
                                    .on_submit(save)
                                    .with_name("filename")
                                    .fixed_width(40),
                            )
                            .child(options),
                    )
                    .button("Save", move |s| {
                        if let Some(name) =
                            s.call_on_name("filename", |ev: &mut EditView| ev.get_content())
                        {
                            save(s, &name);
                        }
                    })
                    .button("Cancel", |s| {
                        s.pop_layer();
                    }),
            )
            .on_event(Key::Esc, |s| {
                s.pop_layer();
            }),
        ),
    ));
}

/// Writes the same page as `tbtrace dump --html`.
fn write_page(trace: &Trace, path: &Path) -> io::Result<()> {
    let mut devices = match saved() {
        Some(saved) => saved.state.devices().to_vec(),
        None => tbtools::find_devices(None)?,
    };
    devices.retain(|d| d.is_router());

    let mut page = HtmlPage::default();
    for record in trace::skip_duplicates(trace.records.iter()) {
        page.add(record, &mut devices)?;
    }

    let has_log = trace.records.iter().any(|r| matches!(r, Record::Log(_)));
    let source = saved().map_or("live", |saved| &saved.file_name);
    let info = HtmlInfo {
        source,
        log: has_log.then_some(source),
        boot: match saved() {
            Some(saved) => saved.state.boot_time(),
            None => util::system_boot_time().ok().map(|t| t.tv_sec()),
        },
        wall: false,
        written: trace.written,
    };

    // We are running as root so be careful not to overwrite anything.
    let mut out = BufWriter::new(File::create_new(path)?);
    page.write(&info, &mut out)?;
    out.flush()
}

fn save_trace(siv: &mut Cursive) {
    fn save(siv: &mut Cursive, name: &str) {
        if name.is_empty() {
            return;
        }
        siv.pop_layer();

        let trace = current_trace(siv);
        let name = name.to_string();

        save_in_background(siv, "trace", move || {
            match write_page(&trace, Path::new(&name)) {
                Ok(()) => format!("Trace saved to {name}"),
                Err(err) => format!("Failed to save trace to {name}: {err}"),
            }
        });
    }

    if current_trace(siv).records.is_empty() {
        show_info(siv, "Nothing to save");
        return;
    }

    let name = match util::local_time_for_file_name() {
        Ok(time) => format!("trace-{time}.html"),
        Err(_) => "trace.html".to_string(),
    };

    build_save_dialog(
        siv,
        "Save as HTML page",
        name,
        DummyView.fixed_height(0),
        save,
    );
}

fn build_trace(siv: &mut Cursive) {
    if let Some(saved) = saved() {
        if !has_entries(&saved.state) {
            show_info(siv, "Trace is not part of the saved state");
            return;
        }
    } else if !trace_supported(siv) {
        return;
    }

    let mut header = SpannedString::new();
    header.append_styled(
        " Timestamp     Function PDF / CS                  Domain Route      Adapter",
        theme::dialog_label(),
    );
    let headers = TextView::new(header);

    let entries = scroll_list(
        SelectView::<usize>::new()
            .on_submit(view_record)
            .with_name(VIEW_ENTRIES),
    );

    siv.add_layer(ThemedView::new(
        theme::dialog(),
        Layer::new(
            OnEventView::new(
                Dialog::around(
                    LinearLayout::vertical()
                        .child(headers)
                        .child(entries)
                        .with_name(VIEW_TRACE),
                )
                .button("Close", |s| {
                    close_dialog(s, DIALOG_TRACE);
                })
                .title("Trace")
                .title_position(HAlign::Left)
                .with_name(DIALOG_TRACE),
            )
            .on_event(Key::F1, |s| {
                let title = match saved() {
                    Some(_) => "View saved tracing buffer",
                    None => "View system live tracing buffer",
                };
                build_help(s, title, &TRACE_COMMANDS);
            })
            .on_event(Key::F2, live(clear_trace))
            .on_event(Key::F5, live(reading("trace", read_entries)))
            .on_event('q', |s| {
                close_dialog(s, DIALOG_TRACE);
            })
            .on_event(Key::F6, jump_trace)
            .on_event(Key::F7, filter_trace)
            .on_event(Key::F8, save_trace)
            .on_event('/', search_trace)
            .on_event('n', |s| find_record(s, true))
            .on_event('N', |s| find_record(s, false))
            .on_event('p', jump_pair)
            .on_event(Key::Esc, |s| {
                close_dialog(s, DIALOG_TRACE);
            }),
        )
        .wrap_with(|v| FitView::new(v, footer_height(&TRACE_COMMANDS))),
    ));

    read_entries(siv);

    set_footer(siv, &TRACE_COMMANDS);
}

struct DromField {
    name: String,
    value: String,
}

struct DromItem {
    offset: usize,
    name: String,
    summary: String,
    fields: Vec<DromField>,
    bytes: Vec<u8>,
}

impl DromItem {
    fn offset(&self) -> usize {
        self.offset
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn summary(&self) -> &str {
        &self.summary
    }

    fn fields(&self) -> &[DromField] {
        &self.fields
    }

    fn new(offset: usize, bytes: &[u8], entry: &DromEntry) -> Self {
        let mut summary = String::new();
        let mut fields = Vec::new();
        let name: &str;

        summary.push_str(&format!("{offset:04x}   "));
        summary.push_str(if entry.is_adapter() {
            "Adapter "
        } else {
            "Generic "
        });

        match entry {
            DromEntry::Adapter {
                disabled,
                adapter_num,
            } => {
                name = "Adapter";
                summary.push_str(&format!("{name} {adapter_num}"));

                fields.push(DromField {
                    name: "Adapter Number".to_string(),
                    value: adapter_num.to_string(),
                });
                fields.push(DromField {
                    name: "Adapter Disabled".to_string(),
                    value: yesno(if *disabled { 1 } else { 0 }).to_string(),
                });
            }

            DromEntry::UnusedAdapter { adapter_num } => {
                name = "Unused Adapter";
                summary.push_str(&format!("{name} {adapter_num}"));

                fields.push(DromField {
                    name: "Adapter Number".to_string(),
                    value: adapter_num.to_string(),
                });
            }

            DromEntry::DisplayPortAdapter {
                adapter_num,
                preferred_lane_adapter_num,
                preference_valid,
            } => {
                name = "DisplayPort Adapter";
                summary.push_str(&format!("{name} {adapter_num}"));

                fields.push(DromField {
                    name: "Adapter Number".to_string(),
                    value: format!("{adapter_num}"),
                });
                fields.push(DromField {
                    name: "Preferred Lane Adapter".to_string(),
                    value: format!("{preferred_lane_adapter_num}"),
                });
                fields.push(DromField {
                    name: "Preference Valid".to_string(),
                    value: yesno(if *preference_valid { 1 } else { 0 }).to_string(),
                });
            }

            DromEntry::LaneAdapter {
                adapter_num,
                lane_1_adapter,
                dual_lane_adapter,
                dual_lane_adapter_num,
            } => {
                name = "Lane Adapter";
                summary.push_str(&format!("{name} {adapter_num}",));

                fields.push(DromField {
                    name: "Adapter Number".to_string(),
                    value: adapter_num.to_string(),
                });
                fields.push(DromField {
                    name: "Lane 1 Adapter".to_string(),
                    value: yesno(if *lane_1_adapter { 1 } else { 0 }).to_string(),
                });
                fields.push(DromField {
                    name: "Dual Lane Link Capable".to_string(),
                    value: yesno(if *dual_lane_adapter { 1 } else { 0 }).to_string(),
                });
                fields.push(DromField {
                    name: "Sec Adapter Num".to_string(),
                    value: format!("{dual_lane_adapter_num}"),
                });
            }

            DromEntry::PcieUpAdapter {
                adapter_num,
                function_num,
                device_num,
            } => {
                name = "PCIe Upstream Adapter";
                summary.push_str(&format!("{name} {adapter_num}"));

                fields.push(DromField {
                    name: "Adapter Number".to_string(),
                    value: adapter_num.to_string(),
                });
                fields.push(DromField {
                    name: "Device".to_string(),
                    value: format!("{device_num:02x}.{function_num:x}"),
                });
            }

            DromEntry::PcieDownAdapter {
                adapter_num,
                function_num,
                device_num,
            } => {
                name = "PCIe Downstream Adapter";
                summary.push_str(&format!("{name} {adapter_num}"));

                fields.push(DromField {
                    name: "Adapter Number".to_string(),
                    value: adapter_num.to_string(),
                });
                fields.push(DromField {
                    name: "Device".to_string(),
                    value: format!("{device_num:02x}.{function_num:x}"),
                });
            }

            DromEntry::Generic { kind, .. } => {
                name = "Generic Entry";
                summary.push_str(&format!("{name} {kind:#x}"));
            }

            DromEntry::AsciiVendorName(vendor) => {
                name = "ASCII Vendor Name";
                summary.push_str(name);

                fields.push(DromField {
                    name: "Vendor Name".to_string(),
                    value: vendor.to_string(),
                });
            }

            DromEntry::AsciiModelName(model) => {
                name = "ASCII Model Name";
                summary.push_str(name);

                fields.push(DromField {
                    name: "Model Name".to_string(),
                    value: model.to_string(),
                });
            }

            DromEntry::Utf16VendorName(vendor) => {
                name = "UTF16 Vendor Name";
                summary.push_str(name);

                fields.push(DromField {
                    name: "Vendor Name".to_string(),
                    value: vendor.to_string(),
                });
            }

            DromEntry::Utf16ModelName(model) => {
                name = "UTF16 Model Name";
                summary.push_str(name);

                fields.push(DromField {
                    name: "Model Name".to_string(),
                    value: model.to_string(),
                });
            }

            DromEntry::Tmu { mode, rate } => {
                name = "TMU Minimum Requirement";
                summary.push_str(name);

                fields.push(DromField {
                    name: "TMU Mode".to_string(),
                    value: match mode {
                        TmuMode::Unknown => "Unknown",
                        TmuMode::Off => "Off",
                        TmuMode::Unidirectional => "Unidirectional",
                        TmuMode::Bidirectional => "Bidirectional",
                    }
                    .to_string(),
                });
                fields.push(DromField {
                    name: "TMU Rate".to_string(),
                    value: match rate {
                        TmuRate::Unknown => "Unknown",
                        TmuRate::HiFi => "HiFi",
                        TmuRate::LowRes => "LowRes",
                    }
                    .to_string(),
                });
            }

            DromEntry::ProductDescriptor {
                usb4_version:
                    Version {
                        major: usb4_major,
                        minor: usb4_minor,
                    },
                vendor,
                product,
                fw_version:
                    Version {
                        major: fw_major,
                        minor: fw_minor,
                    },
                test_id,
                hw_revision,
            } => {
                name = "Product Descriptor";
                summary.push_str(name);

                fields.push(DromField {
                    name: "bcdUSBSpec".to_string(),
                    value: format!("{usb4_major:x}.{usb4_minor:x}"),
                });
                fields.push(DromField {
                    name: "idVendor".to_string(),
                    value: match vendor::name(*vendor) {
                        Some(name) => format!("{vendor:04x} → {name}"),
                        None => format!("{vendor:04x}"),
                    },
                });
                fields.push(DromField {
                    name: "idProduct".to_string(),
                    value: format!("{product:04x}"),
                });
                fields.push(DromField {
                    name: "bcdProductFWRevision".to_string(),
                    value: format!("{fw_major:x}.{fw_minor:x}"),
                });
                fields.push(DromField {
                    name: "TID".to_string(),
                    value: format!("{test_id:04x}"),
                });
                fields.push(DromField {
                    name: "productHWRevision".to_string(),
                    value: format!("{hw_revision}"),
                });
            }

            DromEntry::SerialNumber {
                lang_id,
                serial_number,
            } => {
                name = "Serial Number";
                summary.push_str(name);

                fields.push(DromField {
                    name: "wLANGID".to_string(),
                    value: format!("{lang_id}"),
                });
                fields.push(DromField {
                    name: "SerialNumber".to_string(),
                    value: serial_number.to_string(),
                });
            }

            DromEntry::Usb3PortMapping(mappings) => {
                name = "USB Port Mapping";
                summary.push_str(name);

                for mapping in mappings {
                    fields.push(DromField {
                        name: "USB3 Port Number".to_string(),
                        value: format!("{}", mapping.usb3_port_num),
                    });
                    fields.push(DromField {
                        name: "xHCI Index".to_string(),
                        value: format!("{}", mapping.xhci_index),
                    });
                    fields.push(DromField {
                        name: "USB Type-C".to_string(),
                        value: yesno(if mapping.usb_type_c { 1 } else { 0 }).to_string(),
                    });
                    fields.push(DromField {
                        name: "PD Port Number".to_string(),
                        value: format!("{}", mapping.pd_port_num),
                    });
                    fields.push(DromField {
                        name: "Tunneling Support".to_string(),
                        value: yesno(if mapping.tunneling { 1 } else { 0 }).to_string(),
                    });
                    fields.push(DromField {
                        name: "USB3 Adapter Number".to_string(),
                        value: format!("{}", mapping.usb3_adapter_num),
                    });
                }
            }

            DromEntry::SingleDataPath(pref) => {
                name = "Preferred Single Data Path";
                summary.push_str(name);

                fields.push(DromField {
                    name: "Preference: ".to_string(),
                    value: match pref {
                        SingleDataPathPreference::PcieTunneling => String::from("PCIe Tunneling"),
                        SingleDataPathPreference::Usb3GtTunneling => {
                            String::from("USB3 Gen T Tunneling")
                        }
                        SingleDataPathPreference::Reserved(v) => format!("Reserved {v}"),
                    }
                    .to_string(),
                });
            }

            DromEntry::DptxRanking {
                adapter_num,
                nrr,
                mh,
                preferred_order,
                mu,
                records,
            } => {
                name = "DPTX Ranking";
                summary.push_str(name);

                fields.push(DromField {
                    name: "Adapter".to_string(),
                    value: format!("{adapter_num}").to_string(),
                });
                fields.push(DromField {
                    name: "NRR".to_string(),
                    value: format!("{nrr}").to_string(),
                });
                fields.push(DromField {
                    name: "MST Hub".to_string(),
                    value: yesno(if *mh { 1 } else { 0 }).to_string(),
                });
                fields.push(DromField {
                    name: "Preferred Order".to_string(),
                    value: format!("{preferred_order}").to_string(),
                });
                if *mh {
                    fields.push(DromField {
                        name: "MST Upstream".to_string(),
                        value: format!("{mu}").to_string(),
                    });
                }
                for record in records {
                    fields.push(DromField {
                        name: "Rank Type".to_string(),
                        value: match record.rank_type {
                            RankType::Power => "Power".to_string(),
                            RankType::Performance => "Performance".to_string(),
                            RankType::Reserved(v) => format!("Reserved {v}"),
                        },
                    });
                    fields.push(DromField {
                        name: "Rank".to_string(),
                        value: format!("{}", record.rank),
                    });
                }
            }

            DromEntry::EmbeddedLink(adapter) => {
                name = "Embedded USB4 Link";
                summary.push_str(name);

                fields.push(DromField {
                    name: "Adapter Number".to_string(),
                    value: format!("{adapter}").to_string(),
                });
            }

            DromEntry::Unknown(_) => {
                name = "Unknown Entry";
                summary.push_str(name);
            }
        }

        Self {
            name: name.to_string(),
            offset,
            summary,
            fields,
            bytes: bytes.to_vec(),
        }
    }
}

fn view_drom_item(siv: &mut Cursive, item: &DromItem) {
    let mut content = LinearLayout::vertical();

    let fields = item.fields();

    if fields.is_empty() {
        let mut data = SpannedString::new();

        item.bytes.chunks(8).for_each(|chunk| {
            for byte in chunk {
                data.append(format!("{byte:02x} "));
            }
            let fill = 8 * (2 + 1) - chunk.len() * 3;
            data.append(" ".repeat(fill).to_string());
            data.append(util::bytes_to_ascii(chunk));
            data.append("\n");
        });

        content.add_child(TextView::new(data));
    } else {
        let mut l = LinearLayout::vertical();
        let mut longest = 0;
        fields.iter().for_each(|f| {
            longest = std::cmp::max(f.name.len(), longest);
        });
        for DromField { name, value } in fields {
            l.add_child(build_dialog_detail(&format!("{name}:"), longest + 2, value));
        }

        content.add_child(scroll_view(l).max_height(20));
    }

    siv.add_layer(ThemedView::new(
        theme::dialog(),
        Layer::new(
            scroll_keys(OnEventView::new(
                Dialog::around(content)
                    .button("Close", |s| {
                        s.pop_layer();
                    })
                    .title(format!("{} @ {:#x}", item.name(), item.offset()))
                    .title_position(HAlign::Left),
            ))
            .on_event('q', |s| {
                s.pop_layer();
            })
            .on_event(Key::Esc, |s| {
                s.pop_layer();
            }),
        ),
    ));
}

fn build_drom(siv: &mut Cursive) {
    const COMMANDS: [Command; 3] = [
        Command {
            key: "q/ESC",
            desc: "Close",
            help: "Close the dialog",
            menu: true,
        },
        Command {
            key: "↵/ENTER",
            desc: "View",
            help: "View details of a selected DROM entry",
            menu: true,
        },
        Command {
            key: "F1",
            desc: "Help",
            help: "Show this help",
            menu: true,
        },
    ];

    if !check_router(siv) {
        return;
    }

    let devices: &mut SelectView<Device> = &mut siv.find_name(DEVICES).unwrap();
    let index = devices.selected_id().unwrap();
    let device = devices.get_item_mut(index).unwrap().1;

    if let Err(err) = device.read_drom() {
        show_info(siv, &format!("Failed to read device DROM: {err}"));
        return;
    }

    let drom = device.drom();
    if drom.is_none() {
        show_info(siv, "No DROM found for device");
        return;
    }
    let drom = drom.unwrap();

    let mut header = LinearLayout::vertical();

    if drom.is_tb3_compatible() {
        let mut line = SpannedString::new();
        line.append_styled(format!("{:>8} ", "CRC8:"), theme::dialog_label());
        line.append(format!("{:#x} ", drom.crc8().unwrap()));
        if drom.is_crc8_valid() {
            line.append_styled("✔", theme::drom_crc_ok());
        } else {
            line.append_styled("✘", theme::drom_crc_bad());
        }
        header.add_child(TextView::new(line));

        header.add_child(build_dialog_detail(
            "UUID:",
            8,
            &format!("{:#x}", drom.uuid().unwrap()),
        ));
    }

    let mut line = SpannedString::new();
    line.append_styled(format!("{:>8} ", "CRC32:"), theme::dialog_label());
    line.append(format!("{:#x} ", drom.crc32()));
    if drom.is_crc32_valid() {
        line.append_styled("✔", theme::drom_crc_ok());
    } else {
        line.append_styled("✘", theme::drom_crc_bad());
    }
    header.add_child(TextView::new(line));

    header.add_child(build_dialog_detail(
        "Version:",
        8,
        &format!(
            "{} ({})",
            drom.version(),
            if drom.is_tb3_compatible() {
                "Thunderbolt 3 Compatible"
            } else {
                "USB4"
            }
        ),
    ));

    let mut drom_entries = SelectView::new().on_submit(view_drom_item);
    let mut entries = drom.entries();

    while let Some(entry) = entries.next() {
        let value = DromItem::new(entries.start(), entries.bytes(), &entry);
        drom_entries.add_item(value.summary().to_string(), value);
    }

    let mut headers = SpannedString::new();
    headers.append_styled("Offset Type    Entry", theme::dialog_label());
    let headers = TextView::new(headers);

    siv.add_layer(ThemedView::new(
        theme::dialog(),
        Layer::new(
            OnEventView::new(
                Dialog::around(
                    LinearLayout::vertical()
                        .child(header)
                        .child(DummyView)
                        .child(headers)
                        .child(scroll_list(drom_entries)),
                )
                .button("Close", |s| {
                    close_dialog(s, DIALOG_DROM);
                })
                .title("DROM")
                .title_position(HAlign::Left)
                .with_name(DIALOG_DROM),
            )
            .on_event(Key::F1, |s| {
                build_help(s, "Show router DROM contents", &COMMANDS);
            })
            .on_event('q', |s| {
                close_dialog(s, DIALOG_DROM);
            })
            .on_event(Key::Esc, |s| {
                close_dialog(s, DIALOG_DROM);
            })
            .min_width(60),
        )
        .wrap_with(|v| FitView::new(v, footer_height(&COMMANDS))),
    ));

    set_footer(siv, &COMMANDS);
}

struct EventEntry {
    timestamp: TimeVal,
    r#type: String,
    name: String,
    change_event: Option<ChangeEvent>,
}

fn view_event(siv: &mut Cursive, entry: &EventEntry) {
    let mut content = LinearLayout::vertical();
    content.add_child(build_dialog_detail("Type:", 16, &entry.r#type));
    content.add_child(build_dialog_detail("Device:", 16, &entry.name));

    if let Some(ref change_event) = entry.change_event {
        match change_event {
            ChangeEvent::Router { authorized } => content.add_child(build_dialog_detail(
                "Authorized:",
                16,
                &format!("{authorized}"),
            )),
            ChangeEvent::Tunnel { event, details } => {
                content.add_child(build_dialog_detail("Tunnel event:", 16, &event.to_string()));
                if let Some(details) = details {
                    content.add_child(build_dialog_detail("Tunnel details:", 16, details));
                }
            }
        }
    }

    let title = format!(
        "Event @{}.{:06} ",
        entry.timestamp.tv_sec(),
        entry.timestamp.tv_usec()
    );

    siv.add_layer(ThemedView::new(
        theme::dialog(),
        Layer::new(
            OnEventView::new(
                Dialog::around(LinearLayout::vertical().child(content))
                    .button("Close", |s| {
                        s.pop_layer();
                    })
                    .title(title),
            )
            .on_event('q', |s| {
                s.pop_layer();
            })
            .on_event(Key::Esc, |s| {
                s.pop_layer();
            }),
        ),
    ));
}

fn clear_events(siv: &mut Cursive) {
    let entries: &mut SelectView<EventEntry> = &mut siv.find_name(VIEW_EVENTS).unwrap();
    entries.clear();
}

fn build_events(siv: &mut Cursive) {
    const COMMANDS: [Command; 3] = [
        Command {
            key: "q/ESC",
            desc: "Close",
            help: "Close the dialog",
            menu: true,
        },
        Command {
            key: "F1",
            desc: "Help",
            help: "Show this help",
            menu: true,
        },
        Command {
            key: "F2",
            desc: "Clear",
            help: "Clear all events",
            menu: true,
        },
    ];

    let mut header = SpannedString::new();
    header.append_styled("Timestamp     Event  Device", theme::dialog_label());

    let entries = scroll_list(
        SelectView::<EventEntry>::new()
            .on_submit(view_event)
            .with_name(VIEW_EVENTS),
    );

    siv.add_layer(ThemedView::new(
        theme::dialog(),
        Layer::new(
            OnEventView::new(
                Dialog::around(
                    LinearLayout::vertical()
                        .child(TextView::new(header))
                        .child(entries),
                )
                .title("Events")
                .title_position(HAlign::Left)
                .button("Ok", |s| {
                    close_dialog(s, DIALOG_EVENTS);
                })
                .with_name(DIALOG_EVENTS),
            )
            .on_event(Key::F1, |s| {
                build_help(s, "View driver reported events", &COMMANDS);
            })
            .on_event(Key::F2, clear_events)
            .on_event(Key::Esc, |s| {
                close_dialog(s, DIALOG_EVENTS);
            })
            .on_event('q', |s| {
                close_dialog(s, DIALOG_EVENTS);
            })
            .min_width(60),
        )
        .wrap_with(|v| FitView::new(v, footer_height(&COMMANDS))),
    ));

    set_footer(siv, &COMMANDS);
}

fn event_entry(event_entry: &EventEntry) -> SpannedString<Style> {
    let mut entry = SpannedString::new();

    entry.append(format!(
        "{:6}.{:06} {:6} {}",
        event_entry.timestamp.tv_sec(),
        event_entry.timestamp.tv_usec(),
        event_entry.r#type,
        event_entry.name,
    ));

    entry
}

fn update_event_view(siv: &mut Cursive, event: &monitor::Event) {
    let Some(mut events) = siv.find_name::<SelectView<EventEntry>>(VIEW_EVENTS) else {
        return;
    };

    let timestamp = util::system_current_timestamp();

    let entry = match *event {
        monitor::Event::Add(ref device) | monitor::Event::Remove(ref device) => EventEntry {
            timestamp,
            r#type: format!("{event}"),
            name: device.name(),
            change_event: None,
        },
        monitor::Event::Change(ref device, ref change_event) => EventEntry {
            timestamp,
            r#type: format!("{event}"),
            name: device.name(),
            change_event: change_event.clone(),
        },
    };

    let was_empty = events.is_empty();
    events.add_item(event_entry(&entry), entry);

    // If the event list was empty (e.g user never selected anything) move the focus to the
    // list to allow user to scroll the items immediately. Without this pressing enter closes
    // the dialog losing the event.
    if was_empty {
        siv.call_on_name(DIALOG_EVENTS, |d: &mut Dialog| {
            d.set_focus(DialogFocus::Content);
        });
        let _ = siv.focus_name(VIEW_EVENTS);
    }
}

fn build_detail(label: &str, value: String) -> impl View {
    let mut line = SpannedString::new();

    line.append_styled(format!("{label:>21} "), theme::label());
    line.append(value);

    TextView::new(line)
}

fn link_speed(device: &Device) -> Option<String> {
    let rx_lanes = device.rx_lanes()?;
    let tx_lanes = device.tx_lanes()?;

    Some(format!(
        "{}/{} Gb/s, lanes {rx_lanes}/{tx_lanes}",
        device.rx_speed()? * rx_lanes,
        device.tx_speed()? * tx_lanes,
    ))
}

fn add_domain_details(l: &mut LinearLayout, domain: &Device) {
    if let Some(security_level) = domain.security_level() {
        l.add_child(build_detail("Security Level:", security_level.to_string()));
    }
    if let Some(deauthorization) = domain.deauthorization() {
        l.add_child(build_detail(
            "Deauthorization:",
            yesno(deauthorization.into()).into(),
        ));
    }
    if let Some(iommu) = domain.iommu_dma_protection() {
        l.add_child(build_detail(
            "IOMMU DMA protection:",
            yesno(iommu.into()).into(),
        ));
    }
}

fn add_service_details(l: &mut LinearLayout, service: &Device) {
    if let Some(key) = service.service_key() {
        l.add_child(build_detail("Key:", printable(&key)));
    }
    if let Some(id) = service.protocol_id() {
        l.add_child(build_detail("Protocol ID:", id.to_string()));
    }
    if let Some(version) = service.protocol_version() {
        l.add_child(build_detail("Protocol version:", version.to_string()));
    }
    if let Some(revision) = service.protocol_revision() {
        l.add_child(build_detail("Protocol revision:", revision.to_string()));
    }
    if let Some(settings) = service.protocol_settings() {
        l.add_child(build_detail(
            "Protocol settings:",
            format!("{settings:08x}"),
        ));
    }

    // This is not saved.
    if service.is_saved() {
        return;
    }

    let driver = fs::read_link(service.sysfs_path().join("driver"))
        .ok()
        .and_then(|path| Some(path.file_name()?.to_string_lossy().into_owned()))
        .unwrap_or_else(|| String::from("None"));
    l.add_child(build_detail("Driver:", driver));
}

// Only uses what is in sysfs because reading the registers is slow and wakes up the routers.
fn build_details(siv: &mut Cursive, device: &Device) {
    // Update the textview with the currently selected item.
    siv.call_on_name(DETAILS, |l: &mut LinearLayout| {
        l.clear();

        // Same names as in tblist.
        let kind = match device.kind() {
            Kind::Domain => "Domain",
            Kind::Router => "Router",
            Kind::Xdomain => "XDomain",
            Kind::Retimer => "Retimer",
            Kind::Service => "Service",
            _ => "Unknown",
        };
        l.add_child(build_detail("Type:", kind.into()));

        l.add_child(build_detail(
            "Domain:",
            format!("{}", device.domain_index()),
        ));
        if device.is_domain() {
            add_domain_details(l, device);
        } else {
            l.add_child(build_detail("Route:", format!("{:x}", device.route())));
        }

        if device.kind() == Kind::Retimer {
            l.add_child(build_detail("Adapter:", device.adapter_num().to_string()));
            l.add_child(build_detail("Index:", device.index().to_string()));
        }
        if device.is_service() {
            l.add_child(build_detail("Index:", device.index().to_string()));
            add_service_details(l, device);
        }

        if !device.is_domain() && !device.is_service() {
            let with_name = |id: u16, name: Option<String>| {
                printable(format!("{id:04x} {}", name.unwrap_or_default()).trim_end())
            };
            let vendor_name = if device.kind() == Kind::Retimer {
                vendor::name(device.vendor()).map(String::from)
            } else {
                device.vendor_name()
            };
            l.add_child(build_detail(
                "Vendor:",
                with_name(device.vendor(), vendor_name),
            ));
            l.add_child(build_detail(
                "Product:",
                with_name(device.device(), device.device_name()),
            ));
        }

        if let Some(unique_id) = device.unique_id() {
            l.add_child(build_detail("UUID:", unique_id));
        }

        if let Some(generation) = device.generation() {
            let generation = match generation {
                1..=3 => format!("Thunderbolt {generation}"),
                4 => {
                    let version = device.usb4_version().unwrap();
                    format!("USB4 {}.{}", version.major, version.minor)
                }
                _ => String::from("Unknown"),
            };
            l.add_child(build_detail("Generation:", generation));
        }

        if let Some(nvm_version) = device.nvm_version() {
            l.add_child(build_detail(
                "NVM version:",
                format!("{:x}.{:x}", nvm_version.major, nvm_version.minor),
            ));
        }

        if let Some(link_mode) = device.link_mode() {
            l.add_child(build_detail("Link:", link_mode.to_string()));
        }

        if let Some(speed) = link_speed(device) {
            l.add_child(build_detail("Speed (Rx/Tx):", speed));
        }

        // Device router
        if device.is_device_router()
            && let Some(authorized) = device.authorized()
        {
            let mut line = SpannedString::new();

            line.append_styled(format!("{:>21} ", "Authorized:"), theme::label());
            if authorized {
                line.append_styled("Yes", theme::authorized());
            } else {
                line.append("No");
            }

            l.add_child(TextView::new(line));
        }

        l.add_child(build_detail("Kernel name:", device.kernel_name()));

        l.add_child(build_detail(
            "sysfs path:",
            device.sysfs_path().as_path().to_str().unwrap().to_string(),
        ));

        if device.is_router() {
            l.add_child(build_detail(
                "debugfs path:",
                device
                    .debugfs_path()
                    .as_path()
                    .to_str()
                    .unwrap()
                    .to_string(),
            ));
        }
    });
}

fn refresh_devices(siv: &mut Cursive) {
    let devices: &mut SelectView<Device> = &mut siv.find_name(DEVICES).unwrap();
    // TODO: Should we stop the monitor thread before doing this?
    devices.clear();

    let sink = siv.cb_sink().clone();

    tbtools::find_devices(None)
        .unwrap()
        .into_iter()
        .filter(is_shown)
        .for_each(|d| {
            sink.send(Box::new(move |s: &mut Cursive| {
                add_device(s, d);
            }))
            .unwrap();
        });
}

fn write_state(path: &Path, options: &CaptureOptions) -> io::Result<usize> {
    if options.trace {
        trace::mount()?;
    }

    let state = saved::State::capture_with(options)?;
    // We are running as root so be careful not to overwrite anything.
    state.write(File::create_new(path)?)?;
    Ok(state.errors().len())
}

fn save_state(siv: &mut Cursive) {
    fn save(siv: &mut Cursive, name: &str) {
        if name.is_empty() {
            return;
        }
        let mut is_checked = |name| {
            siv.call_on_name(name, |c: &mut Checkbox| c.is_checked())
                .unwrap_or(false)
        };
        let options = CaptureOptions {
            sideband: is_checked("sideband"),
            trace: is_checked("trace"),
            dmesg: is_checked("dmesg"),
        };
        siv.pop_layer();

        let name = name.to_string();

        save_in_background(siv, "state", move || {
            match write_state(Path::new(&name), &options) {
                Ok(0) => format!("State saved to {name}"),
                Ok(errors) => format!("State saved to {name}, {errors} reads failed"),
                Err(err) => format!("Failed to save state to {name}: {err}"),
            }
        });
    }

    let name = match util::local_time_for_file_name() {
        Ok(time) => format!("state-{time}.json"),
        Err(_) => "state.json".to_string(),
    };

    let option = |name: &str, label: &str| {
        LinearLayout::horizontal()
            .child(Checkbox::new().with_name(name))
            .child(TextView::new(format!(" {label}")))
    };
    let options = LinearLayout::vertical()
        .child(option("sideband", "Include sideband registers"))
        .child(option("trace", "Include trace buffer"))
        .child(option("dmesg", "Include kernel log"));

    build_save_dialog(siv, "Save state of all devices", name, options, save);
}

/// Returns callback that calls `f` only if there is hardware behind the devices.
fn live(f: impl Fn(&mut Cursive)) -> impl Fn(&mut Cursive) {
    move |siv| {
        if saved().is_some() {
            show_info(siv, "Not available because this is a saved state");
        } else {
            f(siv);
        }
    }
}

/// Tells the user what is being read while `f` runs.
fn reading(what: &'static str, f: fn(&mut Cursive)) -> impl Fn(&mut Cursive) {
    move |siv| {
        // This does not access the hardware so it is fast.
        if saved().is_some() {
            f(siv);
            return;
        }

        let text = format!("Reading {what}...");
        let size = (text.len(), 1);
        let sink = siv.cb_sink().clone();
        let started = AtomicBool::new(false);

        // Nothing is drawn while `f` runs so start it only when this is on the screen.
        let text = Canvas::new(text)
            .with_draw(move |text, printer| {
                printer.print((0, 0), text);
                if !started.swap(true, Ordering::Relaxed) {
                    // Fails only if we are exiting.
                    let _ = sink.send(Box::new(move |s: &mut Cursive| {
                        // The device can be gone already.
                        if s.find_name::<Dialog>(DIALOG_READING).is_some() {
                            s.pop_layer();
                            f(s);
                        }
                    }));
                }
            })
            .with_required_size(move |_, _| size.into());

        siv.add_layer(ThemedView::new(
            theme::dialog(),
            Layer::new(
                OnEventView::new(Dialog::around(text).with_name(DIALOG_READING))
                    .on_pre_event(EventTrigger::any(), |_| ()),
            ),
        ));
    }
}

fn build_devices() -> impl View {
    let mut devices: SelectView<Device> = SelectView::new();

    devices.set_on_select(build_details);
    scroll_list(NamedView::new(DEVICES, devices))
        .on_event(Key::F2, live(authorize_device))
        .on_event(Key::F3, live(enable_trace))
        .on_event(Key::F4, reading("trace", build_trace))
        .on_event(Key::F5, live(refresh_devices))
        .on_event(Key::F6, reading("adapters", build_adapters))
        .on_event(Key::F7, reading("paths", build_paths))
        .on_event(Key::F8, reading("registers", build_registers))
        .on_event(Key::F9, reading("registers", build_tmu))
        .on_event(Key::F10, reading("DROM", build_drom))
        .on_event(Key::F11, live(build_events))
        .on_event(Key::F12, build_tunnels)
        .on_event('e', live(save_state))
}

fn build_device_list(siv: &mut Cursive) {
    let devices = build_devices();
    let footer = ThemedView::new(
        theme::footer(),
        Layer::new(TextView::new("").center().with_name(FOOTER)),
    );

    // The dialogs do not cover this so it is always visible.
    let mut banner = LinearLayout::vertical();
    if let Some(saved) = saved() {
        banner.add_child(ThemedView::new(
            theme::saved(),
            Layer::new(
                TextView::new(saved.description.as_str())
                    .no_wrap()
                    .center()
                    .full_width(),
            ),
        ));
    }

    siv.add_fullscreen_layer(ThemedView::new(
        theme::device_list(),
        Layer::new(
            LinearLayout::new(Orientation::Vertical)
                .child(
                    Dialog::around(LinearLayout::new(Orientation::Vertical).child(devices))
                        .title("⚡ Devices")
                        .full_width()
                        .min_height(10),
                )
                .child(
                    Dialog::around(
                        LinearLayout::new(Orientation::Vertical)
                            .child(LinearLayout::new(Orientation::Vertical).with_name(DETAILS))
                            .full_width(),
                    )
                    .title("Details")
                    .full_height(),
                )
                .child(banner)
                .child(footer),
        ),
    ));

    set_footer(siv, &MAIN_COMMANDS);
}

fn add_keys(siv: &mut Cursive) {
    siv.add_global_callback('q', |s| s.quit());
    siv.add_global_callback(Event::Key(Key::Esc), |s| s.quit());
    siv.add_global_callback(Event::Key(Key::F1), |s| {
        build_help(
            s,
            "Thunderbolt/USB4 live device manager and monitor.",
            &MAIN_COMMANDS,
        );
    });
}

fn is_shown(device: &Device) -> bool {
    matches!(
        device.kind(),
        Kind::Domain | Kind::Router | Kind::Xdomain | Kind::Retimer | Kind::Service
    )
}

fn device_name(device: &Device) -> String {
    let mut name = device.name();

    if let Some(device_name) = device.device_name() {
        name.push_str(&format!(" {device_name}"));
    } else if let Some(service_key) = device.service_key() {
        name.push_str(&format!(" {}", printable(&service_key)));
    } else if device.kind() == Kind::Retimer {
        if let Some(vendor_name) = vendor::name(device.vendor()) {
            name.push_str(&format!(" {vendor_name}"));
        }
        name.push_str(" Retimer");
    }

    name
}

// Label of an item cannot be changed if there are other references to it, for example from
// selection() or from the returned callbacks, so make sure they are dropped before calling this.
fn update_device_tree(devices: &mut SelectView<Device>) {
    let tree = Tree::new(devices.iter().map(|(_, d)| d));
    devices.sort_by_key(|d| tree.path(d));

    let paths: Vec<_> = devices.iter().map(|(_, d)| tree.path(d)).collect();

    for index in 0..paths.len() {
        if let Some((label, device)) = devices.get_item_mut(index) {
            *label = format!("{}{}", tree::lines(&paths, index), device_name(device)).into();
        }
    }
}

fn add_device(siv: &mut Cursive, device: Device) {
    close_dialog(siv, DIALOG_NO_DEVICES);

    let devices: &mut SelectView<Device> = &mut siv.find_name(DEVICES).unwrap();
    // Most of the views are only for routers so don't leave the domain selected when its host router
    // is added.
    let selected = devices
        .selection()
        .filter(|_| devices.iter().any(|(_, d)| d.is_router()))
        .map(|d| d.kernel_name());

    devices.add_item(device_name(&device), device);
    // Make sure it lands in the correct position.
    update_device_tree(devices);

    // If there is device selected, move the selection back to that device. If it is the first
    // router then select it and update the details view now.
    let cb = if let Some(selected) = selected {
        let index = devices
            .iter()
            .position(|(_, d)| d.kernel_name() == selected)
            .unwrap();
        devices.set_selection(index)
    } else {
        let index = devices.iter().position(|(_, d)| d.is_router());
        devices.set_selection(index.unwrap_or(0))
    };

    cb(siv);
}

fn remove_device(siv: &mut Cursive, device: Device) {
    let devices: &mut SelectView<Device> = &mut siv.find_name(DEVICES).unwrap();
    let id = devices.selected_id();
    let name = device.kernel_name();
    let index = devices.iter().position(|(_, d)| d.kernel_name() == name);

    if let Some(index) = index {
        // This one updates the details view to the next/prev device if any
        devices.remove_item(index)(siv);
        update_device_tree(devices);

        // If if the removed device was the same as selected one close any dialogs that may still
        // refer to it.
        if id == Some(index) {
            close_any_dialog(siv);
        }
    }

    // Clear the details view if there are no devices in the list
    if devices.is_empty() {
        close_any_dialog(siv);

        let l: &mut LinearLayout = &mut siv.find_name(DETAILS).unwrap();
        l.clear();
    }
}

fn update_device_list(siv: &mut Cursive, device: Device) {
    let devices: &mut SelectView<Device> = &mut siv.find_name(DEVICES).unwrap();
    let id = devices.selected_id();
    let name = device.kernel_name();
    let index = devices.iter().position(|(_, d)| d.kernel_name() == name);

    if let Some(index) = index {
        devices.remove_item(index);
        devices.insert_item(index, device_name(&device), device);
        update_device_tree(devices);
        if id == Some(index) {
            let cb = devices.set_selection(index);
            cb(siv);
        }
    }
}

fn handle_event(siv: &mut Cursive, event: monitor::Event) {
    update_event_view(siv, &event);
    update_tunnel_view(siv);

    match event {
        monitor::Event::Add(device) if is_shown(&device) => {
            add_device(siv, device);
        }
        monitor::Event::Remove(device) if is_shown(&device) => {
            remove_device(siv, device);
        }
        monitor::Event::Change(device, _) => {
            if is_shown(&device) {
                update_device_list(siv, device);
            }
            // Make sure to update the open adapter or path views to reflect the changed device.
            update_adapter_view(siv);
            update_path_view(siv);
        }
        _ => (),
    }
}

fn start_monitor(siv: &mut Cursive) {
    let sink = siv.cb_sink().clone();

    thread::spawn(move || {
        let mut monitor = monitor::Builder::new()
            .unwrap()
            .kind(Kind::Router)
            .unwrap()
            .kind(Kind::Domain)
            .unwrap()
            .kind(Kind::Xdomain)
            .unwrap()
            .kind(Kind::Retimer)
            .unwrap()
            .kind(Kind::Service)
            .unwrap()
            .build()
            .unwrap();

        // Get the initial list of devices
        let mut n = 0;
        tbtools::find_devices(None)
            .unwrap()
            .into_iter()
            .filter(is_shown)
            .for_each(|d| {
                n += 1;
                sink.send(Box::new(move |s: &mut Cursive| {
                    add_device(s, d);
                }))
                .unwrap();
            });

        // No devices, show info dialog
        if n == 0 {
            sink.send(Box::new(move |s: &mut Cursive| {
                s.add_layer(ThemedView::new(
                    theme::dialog(),
                    Layer::new(
                        Dialog::info("No Thunderbolt/USB4 devices found")
                            .with_name(DIALOG_NO_DEVICES),
                    ),
                ));
            }))
            .unwrap();
        }

        loop {
            match monitor.poll(None) {
                Err(_) => {
                    // Handle error
                    break;
                }
                Ok(res) if res => {
                    for event in monitor.iter_mut() {
                        sink.send(Box::new(move |s: &mut Cursive| {
                            handle_event(s, event);
                        }))
                        .unwrap();
                    }
                }
                Ok(_) => (),
            }
        }
    });
}

fn add_saved_devices(siv: &mut Cursive, state: &saved::State) {
    for device in state.devices().iter().filter(|d| is_shown(d)) {
        add_device(siv, device.clone());
    }

    if !state.errors().is_empty() {
        let errors = printable_lines(state.errors());
        show_info(
            siv,
            &format!("Could not read these when the state was saved:\n\n{errors}"),
        );
    }
}

pub fn run() {
    let mut siv = cursive::default();
    siv.set_theme(theme::screen());

    build_device_list(&mut siv);
    add_keys(&mut siv);
    match saved() {
        Some(saved) => add_saved_devices(&mut siv, &saved.state),
        None => start_monitor(&mut siv),
    }

    siv.run();
}
