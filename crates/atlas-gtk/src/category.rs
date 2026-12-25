//! Category page (ADR-027): every app of one discover category, best first,
//! in the same rows as the search results; also lists the apps of a
//! publisher (ADR-041). Clicking a row shows the app.

use relm4::adw::{self, prelude::*};
use relm4::gtk;
use relm4::prelude::*;
use relm4::typed_view::list::TypedListView;

use crate::present::ResultData;
use crate::result_row::ResultRow;

/// Tag of the page in the navigation view.
pub const TAG: &str = "category";

pub struct CategoryPage {
    title: String,
    rows: TypedListView<ResultRow, gtk::NoSelection>,
}

#[derive(Debug)]
pub enum Input {
    /// Show these apps (index and row data) under `title`, from the top.
    Show {
        title: String,
        rows: Vec<(usize, ResultData)>,
    },
    /// Redraw the row of the app at this index, if listed.
    RefreshRow(usize, ResultData),
    /// A row was clicked.
    Activate(u32),
}

#[derive(Debug)]
pub enum Output {
    /// Show the app at this index.
    Open(usize),
}

#[relm4::component(pub)]
impl Component for CategoryPage {
    type Init = ();
    type Input = Input;
    type Output = Output;
    type CommandOutput = ();

    view! {
        adw::NavigationPage {
            set_tag: Some(TAG),
            #[watch]
            set_title: &model.title,

            #[wrap(Some)]
            set_child = &adw::ToolbarView {
                add_top_bar = &adw::HeaderBar {},

                #[wrap(Some)]
                set_content = &gtk::ScrolledWindow {
                    set_hscrollbar_policy: gtk::PolicyType::Never,
                    #[wrap(Some)]
                    set_child = &adw::ClampScrollable {
                        set_maximum_size: 820,
                        #[wrap(Some)]
                        #[local_ref]
                        set_child = list -> gtk::ListView {
                            add_css_class: "results",
                        },
                    },
                },
            },
        }
    }

    fn init((): (), root: Self::Root, sender: ComponentSender<Self>) -> ComponentParts<Self> {
        let model = CategoryPage {
            title: String::new(),
            rows: TypedListView::new(),
        };
        let list = &model.rows.view;
        list.set_single_click_activate(true);
        let input = sender.input_sender().clone();
        list.connect_activate(move |_, position| input.emit(Input::Activate(position)));
        let widgets = view_output!();
        ComponentParts { model, widgets }
    }

    fn update(&mut self, message: Input, sender: ComponentSender<Self>, _root: &Self::Root) {
        match message {
            Input::Show { title, rows } => {
                self.title = title;
                self.rows.clear();
                let empty = rows.is_empty();
                self.rows
                    .extend_from_iter(rows.into_iter().map(|(app, data)| ResultRow { app, data }));
                if !empty {
                    self.rows
                        .view
                        .scroll_to(0, gtk::ListScrollFlags::NONE, None);
                }
            }
            Input::RefreshRow(app, data) => {
                if let Some(position) = self.rows.find(|row| row.app == app) {
                    self.rows.remove(position);
                    self.rows.insert(position, ResultRow { app, data });
                }
            }
            Input::Activate(position) => {
                if let Some(item) = self.rows.get(position) {
                    let app = item.borrow().app;
                    sender.output(Output::Open(app)).ok();
                }
            }
        }
    }
}
