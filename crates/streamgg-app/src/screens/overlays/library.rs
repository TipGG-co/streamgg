//! The Overlays library for a signed-in account (SGG-TIPGG-003): the packs
//! TipGG sells, and which ones the account owns. A pack is a theme for the account's widgets: it is
//! applied on TipGG, which StreamGG's token cannot do, and the TipGG sources in the scenes then show
//! it. Everything a pack carries (name, author, description) is untrusted text from TipGG.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext, Context, Entity, Hsla, InteractiveElement, IntoElement,
    ParentElement, Render, Rgba, SharedString, StatefulInteractiveElement, Styled, Subscription,
    Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::{Input, InputState};
use gpui_component::{Selectable as _, h_flex, v_flex};

use crate::components::format::format_money;
use crate::components::states::{empty, error_state, loading};
use crate::components::tipgg::{SessionState, TipggSession, offline_notice, run_async};
use crate::components::{is_press, keyboard_stop, screen_title};
use crate::i18n::{t, t_args};
use crate::services::error::ServiceError;
use crate::services::handle::AppHandle;
use crate::services::tipgg_api::{self, ApiError, Template, TemplateScope};
use crate::services::tipgg_auth::TipggAuth;
use crate::services::tipgg_config;
use crate::theme::{CONTROL_HEIGHT, Palette};

const PAGE_SIZE: usize = 9;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Filter {
    All,
    Full,
    Widget,
}

enum Fetch {
    Loading,
    /// `unavailable`: TipGG did not answer (signed out, unreachable); otherwise it said no.
    Failed {
        unavailable: bool,
        feature_unavailable: bool,
    },
    Loaded(Vec<Template>),
}

/// TipGG sends colours as `#rrggbb`; anything else never reaches a style.
pub fn hex_colour(value: Option<&str>) -> Option<Hsla> {
    let hex = value?.strip_prefix('#')?;
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let rgb = u32::from_str_radix(hex, 16).ok()?;
    Some(
        Rgba {
            r: (rgb >> 16) as f32 / 255.,
            g: (rgb >> 8 & 0xff) as f32 / 255.,
            b: (rgb & 0xff) as f32 / 255.,
            a: 1.,
        }
        .into(),
    )
}

pub struct OverlaysLibrary {
    session: Entity<TipggSession>,
    fetch: Fetch,
    filter: Filter,
    search: Entity<InputState>,
    limit: usize,
    selected: Option<String>,
    /// Whether the account was signed in at the last session change.
    signed_in: bool,
    _subscriptions: Vec<Subscription>,
}

impl OverlaysLibrary {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let session = TipggSession::global(cx);
        let search =
            cx.new(|cx| InputState::new(window, cx).placeholder(t(cx, "overlays.library.search")));
        let signed_in = session.read(cx).state() == SessionState::SignedIn;
        let mut library = Self {
            _subscriptions: vec![
                // A catalogue asked for while signed out failed: ask again once signed in.
                cx.observe(&session, |this, session, cx| {
                    let signed_in = session.read(cx).state() == SessionState::SignedIn;
                    if signed_in && !this.signed_in {
                        this.refetch(cx);
                    }
                    this.signed_in = signed_in;
                    cx.notify();
                }),
                cx.observe(&search, |this, _, cx| {
                    this.limit = PAGE_SIZE;
                    cx.notify();
                }),
            ],
            session,
            fetch: Fetch::Loading,
            filter: Filter::All,
            search,
            limit: PAGE_SIZE,
            selected: None,
            signed_in,
        };
        if signed_in {
            library.refetch(cx);
        }
        library
    }

    /// Asks TipGG for the catalogue. Nothing from one account stays for the next one that signs in:
    /// the list is dropped with the view.
    pub fn refetch(&mut self, cx: &mut Context<Self>) {
        self.fetch = Fetch::Loading;
        cx.notify();
        let Some(app) = AppHandle::try_global(cx).cloned() else {
            return;
        };
        // Without the sign-in service there is nobody to ask (a build without services).
        if app.try_state::<TipggAuth>().is_none() {
            return;
        }
        let answer = run_async(async move { tipgg_api::list_templates(&app).await });
        cx.spawn(async move |this, cx| {
            let result = answer.await.unwrap_or_else(|_| {
                Err(ApiError::Unavailable(ServiceError::internal(
                    "dropped".into(),
                )))
            });
            this.update(cx, |this, cx| this.set(result, cx)).ok();
        })
        .detach();
    }

    pub fn set(&mut self, result: Result<Vec<Template>, ApiError>, cx: &mut Context<Self>) {
        self.fetch = match result {
            Ok(templates) => Fetch::Loaded(templates),
            Err(ApiError::Unavailable(ServiceError::TipggFeatureUnavailable)) => Fetch::Failed {
                unavailable: true,
                feature_unavailable: true,
            },
            Err(ApiError::Unavailable(_)) => Fetch::Failed {
                unavailable: true,
                feature_unavailable: false,
            },
            Err(ApiError::Api { .. }) => Fetch::Failed {
                unavailable: false,
                feature_unavailable: false,
            },
        };
        cx.notify();
    }

    fn price(template: &Template, cx: &App) -> SharedString {
        if template.price.amount == 0 {
            t(cx, "overlays.library.pack.free")
        } else {
            format_money(template.price.amount, &template.price.currency).into()
        }
    }

    fn swatch(template: &Template, p: Palette, height: f32) -> impl IntoElement {
        // The pack's own background and accent: TipGG's catalogue has no thumbnail.
        let background =
            hex_colour(template.look.background.as_deref()).unwrap_or(p.surface_raised);
        let accent = hex_colour(template.look.accent_color.as_deref());
        div()
            .h(px(height))
            .w_full()
            .bg(background)
            .children(accent.map(|accent| div().w(px(48.)).h(px(6.)).m(px(12.)).bg(accent)))
    }

    fn detail(&self, template: &Template, p: Palette, cx: &mut Context<Self>) -> AnyElement {
        let usable = template.owned || template.price.amount == 0;
        let installs = template.installs;
        v_flex()
            .id("pack-detail")
            .debug_selector(|| "pack-detail".into())
            .w(px(380.))
            .border_1()
            .border_color(p.border)
            .bg(p.surface)
            .child(Self::swatch(template, p, 160.))
            .child(
                v_flex()
                    .gap(px(8.))
                    .p(px(16.))
                    .child(div().text_size(px(12.)).text_color(p.text_2).child(t(
                        cx,
                        if template.scope == TemplateScope::Full {
                            "overlays.library.pack.full"
                        } else {
                            "overlays.library.pack.widget"
                        },
                    )))
                    .child(
                        div()
                            .text_size(px(20.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(template.name.clone()),
                    )
                    .child(div().text_size(px(12.)).text_color(p.text_2).child(t_args(
                        cx,
                        "overlays.library.pack.meta",
                        &[("by", &template.by), ("installs", &installs)],
                    )))
                    .child(div().child(template.description.clone()))
                    .when(!template.widget_kinds.is_empty(), |this| {
                        this.child(div().text_size(px(12.)).text_color(p.text_2).child(t_args(
                            cx,
                            "overlays.library.pack.styles",
                            &[("kinds", &template.widget_kinds.join(", "))],
                        )))
                    })
                    .when(!template.includes.is_empty(), |this| {
                        this.child(
                            v_flex()
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .child(t(cx, "overlays.library.pack.includes")),
                                )
                                .children(
                                    template
                                        .includes
                                        .iter()
                                        .map(|item| div().child(item.clone())),
                                ),
                        )
                    })
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(p.text_2)
                            .child(if usable {
                                t(cx, "overlays.library.actions.use")
                            } else {
                                t_args(
                                    cx,
                                    "overlays.library.actions.buy",
                                    &[("price", &Self::price(template, cx))],
                                )
                            }),
                    )
                    .child(
                        Button::new("open-studio")
                            .primary()
                            .label(if usable {
                                t(cx, "overlays.library.actions.open")
                            } else {
                                t_args(
                                    cx,
                                    "overlays.library.actions.buyButton",
                                    &[("price", &Self::price(template, cx))],
                                )
                            })
                            .h(px(CONTROL_HEIGHT))
                            .debug_selector(move || {
                                if usable { "open-studio" } else { "buy-pack" }.into()
                            })
                            .on_click(|_, _, cx| {
                                if let Some(url) = tipgg_config::studio_url() {
                                    crate::platform::browser::open(url.as_str(), cx);
                                }
                            }),
                    ),
            )
            .into_any_element()
    }
}

impl Render for OverlaysLibrary {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let session = self.session.read(cx);
        let handle = session.handle().map(str::to_owned);
        let notice = offline_notice(session, cx);
        let header = v_flex()
            .gap(px(4.))
            .child(screen_title(t(cx, "overlays.library.title")))
            .child(
                div()
                    .text_color(p.text_2)
                    .child(t(cx, "overlays.library.subtitle")),
            );

        let body: AnyElement = match &self.fetch {
            Fetch::Loading => loading(cx, t(cx, "overlays.library.loading")).into_any_element(),
            Fetch::Failed {
                feature_unavailable: true,
                ..
            } => error_state(
                cx,
                t(cx, "tipgg.featureUnavailable.title"),
                t(cx, "tipgg.featureUnavailable.body"),
                None,
            )
            .into_any_element(),
            Fetch::Failed { unavailable, .. } => error_state(
                cx,
                // No TipGG answer reads as "TipGG offline"; an answer that says no uses this screen's wording.
                t(
                    cx,
                    if *unavailable {
                        "tipgg.offline.title"
                    } else {
                        "overlays.library.errorTitle"
                    },
                ),
                t(
                    cx,
                    if *unavailable {
                        "tipgg.offline.unreachable"
                    } else {
                        "overlays.library.errorBody"
                    },
                ),
                Some(
                    Button::new("retry")
                        .label(t(cx, "overlays.library.retry"))
                        .h(px(CONTROL_HEIGHT))
                        .debug_selector(|| "retry".into())
                        .on_click(cx.listener(|this, _, _, cx| this.refetch(cx)))
                        .into_any_element(),
                ),
            )
            .into_any_element(),
            Fetch::Loaded(all) if all.is_empty() => empty(
                cx,
                t(cx, "overlays.library.catalogueEmptyTitle"),
                t(cx, "overlays.library.catalogueEmptyBody"),
                Some(
                    Button::new("retry")
                        .label(t(cx, "overlays.library.retry"))
                        .h(px(CONTROL_HEIGHT))
                        .debug_selector(|| "retry".into())
                        .on_click(cx.listener(|this, _, _, cx| this.refetch(cx)))
                        .into_any_element(),
                ),
            )
            .into_any_element(),
            Fetch::Loaded(all) => {
                let needle = self.search.read(cx).value().trim().to_lowercase();
                let wanted = |template: &Template, filter: Filter| match filter {
                    Filter::All => true,
                    Filter::Full => template.scope == TemplateScope::Full,
                    Filter::Widget => template.scope == TemplateScope::Widget,
                };
                let matches: Vec<&Template> = all
                    .iter()
                    .filter(|template| {
                        wanted(template, self.filter)
                            && (needle.is_empty()
                                || format!(
                                    "{} {} {}",
                                    template.name, template.by, template.description
                                )
                                .to_lowercase()
                                .contains(&needle))
                    })
                    .collect();
                let selected = self
                    .selected
                    .as_ref()
                    .and_then(|id| matches.iter().find(|template| &template.id == id))
                    .or(matches.first())
                    .copied();
                let chips = h_flex().gap(px(4.)).children(
                    [
                        (Filter::All, "all", "overlays.library.filters.all"),
                        (Filter::Full, "full", "overlays.library.filters.full"),
                        (Filter::Widget, "widget", "overlays.library.filters.widget"),
                    ]
                    .map(|(filter, id, key)| {
                        let count = all
                            .iter()
                            .filter(|template| wanted(template, filter))
                            .count();
                        let on = self.filter == filter;
                        Button::new(SharedString::from(format!("filter-{id}")))
                            .label(format!("{} {count}", t(cx, key)))
                            .ghost()
                            .h(px(CONTROL_HEIGHT))
                            .selected(on)
                            .when(on, |button| {
                                button
                                    .bg(p.surface_raised)
                                    .border_b_2()
                                    .border_color(p.accent)
                            })
                            .debug_selector(move || format!("filter-{id}"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.filter = filter;
                                this.limit = PAGE_SIZE;
                                cx.notify();
                            }))
                    }),
                );
                let grid: AnyElement = if matches.is_empty() {
                    empty(
                        cx,
                        t(cx, "overlays.library.emptyTitle"),
                        t(cx, "overlays.library.emptyBody"),
                        Some(
                            Button::new("clear")
                                .label(t(cx, "overlays.library.clear"))
                                .h(px(CONTROL_HEIGHT))
                                .debug_selector(|| "clear".into())
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.filter = Filter::All;
                                    this.search
                                        .update(cx, |search, cx| search.set_value("", window, cx));
                                    cx.notify();
                                }))
                                .into_any_element(),
                        ),
                    )
                    .into_any_element()
                } else {
                    let left = matches.len().saturating_sub(self.limit);
                    h_flex()
                        .gap(px(20.))
                        .items_start()
                        .child(
                            v_flex()
                                .flex_1()
                                .gap(px(16.))
                                .child(h_flex().flex_wrap().gap(px(16.)).children(matches.iter().take(self.limit).map(|template| {
                                    let id = template.id.clone();
                                    let current = selected.is_some_and(|s| s.id == template.id);
                                    let pick = id.clone();
                                    let card = v_flex().id(SharedString::from(format!("pack-{}", template.id)));
                                    keyboard_stop(card, format!("pack-focus-{}", template.id), p.accent, window, cx)
                                        .on_key_down(cx.listener(move |this, event, _, cx| {
                                            if is_press(event) {
                                                this.selected = Some(pick.clone());
                                                cx.notify();
                                            }
                                        }))
                                        .debug_selector({
                                            let id = template.id.clone();
                                            move || format!("pack-{id}")
                                        })
                                        .w(px(220.))
                                        .border_1()
                                        .border_color(if current { p.accent } else { p.border })
                                        .bg(p.surface)
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.selected = Some(id.clone());
                                            cx.notify();
                                        }))
                                        .child(Self::swatch(template, p, 100.))
                                        .child(
                                            v_flex()
                                                .gap(px(2.))
                                                .p(px(12.))
                                                .child(div().text_size(px(12.)).text_color(p.text_2).child(t(
                                                    cx,
                                                    if template.scope == TemplateScope::Full { "overlays.library.pack.full" } else { "overlays.library.pack.widget" },
                                                )))
                                                .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(template.name.clone()))
                                                .child(div().text_size(px(12.)).text_color(p.text_2).child(t_args(
                                                    cx,
                                                    "overlays.library.pack.meta",
                                                    &[("by", &template.by), ("installs", &template.installs)],
                                                )))
                                                .child(
                                                    h_flex()
                                                        .gap(px(8.))
                                                        .child(Self::price(template, cx))
                                                        .when(template.owned, |this| {
                                                            this.child(div().text_color(p.accent).child(t(cx, "overlays.library.pack.owned")))
                                                        }),
                                                ),
                                        )
                                })))
                                .when(left > 0, |this| {
                                    this.child(
                                        Button::new("show-more")
                                            .label(t_args(cx, "overlays.library.showMore", &[("left", &left)]))
                                            .h(px(CONTROL_HEIGHT))
                                            .debug_selector(|| "show-more".into())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.limit += PAGE_SIZE;
                                                cx.notify();
                                            })),
                                    )
                                }),
                        )
                        .children(selected.map(|template| self.detail(template, p, cx)))
                        .into_any_element()
                };
                v_flex()
                    .gap(px(16.))
                    .child(
                        h_flex()
                            .gap(px(16.))
                            .items_center()
                            .child(chips)
                            .child(div().flex_1())
                            .child(
                                div()
                                    .id("overlays-search")
                                    .debug_selector(|| "overlays-search".into())
                                    .w(px(280.))
                                    .child(Input::new(&self.search).min_h(px(CONTROL_HEIGHT))),
                            ),
                    )
                    .child(
                        div()
                            .id("overlays-count")
                            .debug_selector(|| "overlays-count".into())
                            .text_color(p.text_2)
                            .child(t_args(
                                cx,
                                "overlays.library.count",
                                &[("count", &matches.len())],
                            )),
                    )
                    .child(grid)
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(p.text_2)
                            .child(match &handle {
                                Some(handle) => {
                                    t_args(cx, "overlays.library.signedInAs", &[("handle", handle)])
                                }
                                None => t(cx, "overlays.library.signedIn"),
                            }),
                    )
                    .into_any_element()
            }
        };
        let _ = SessionState::SignedIn;
        v_flex()
            .id("overlays-library")
            .debug_selector(|| "overlays-library".into())
            .size_full()
            .overflow_y_scroll()
            .p(px(24.))
            .gap(px(16.))
            .child(header)
            .children(notice)
            .child(body)
    }
}

#[cfg(test)]
mod tests {
    use gpui::{Modifiers, TestAppContext, VisualTestContext};

    use super::{OverlaysLibrary, hex_colour};
    use crate::components::testing::start;
    use crate::components::tipgg::TipggSession;
    use crate::services::error::ServiceError;
    use crate::services::tipgg_api::{ApiError, Look, Money, Template, TemplateScope};
    use crate::services::tipgg_auth::{AccountStatus, TipggAccount};

    fn template(n: u32, scope: TemplateScope, owned: bool, price: i64) -> Template {
        Template {
            id: format!("t{n}"),
            name: format!("Pack {n}"),
            by: "<b>Studio</b>".into(),
            scope,
            widget_kinds: vec!["tip_alert".into()],
            description: format!("Description {n}"),
            includes: vec!["Alert".into()],
            look: Look {
                accent_color: Some("#C6F24E".into()),
                background: Some("url(evil)".into()),
            },
            installs: 1200,
            price: Money {
                amount: price,
                currency: "IDR".into(),
            },
            owned,
        }
    }

    fn open<'a>(
        cx: &'a mut TestAppContext,
        name: &str,
    ) -> (
        gpui::Entity<OverlaysLibrary>,
        &'a mut VisualTestContext,
        std::path::PathBuf,
    ) {
        let dir = start(cx, name);
        let (library, cx) = cx.add_window_view(OverlaysLibrary::new);
        (library, cx, dir)
    }

    #[test]
    fn only_a_plain_hex_colour_reaches_a_style() {
        assert!(hex_colour(Some("#C6F24E")).is_some());
        assert!(hex_colour(Some("#fff")).is_none());
        assert!(hex_colour(Some("url(javascript:alert(1))")).is_none());
        assert!(hex_colour(Some("#GGGGGG")).is_none());
        assert!(hex_colour(None).is_none());
    }

    #[gpui::test]
    fn loads_then_filters_searches_and_pages_the_catalogue(cx: &mut TestAppContext) {
        let (library, cx, dir) = open(cx, "overlays-library");
        assert!(cx.debug_bounds("overlays-library").is_some());
        assert!(
            cx.debug_bounds("loading").is_some(),
            "loading until TipGG answers"
        );
        let packs: Vec<_> = (1..=12)
            .map(|n| {
                template(
                    n,
                    if n % 3 == 0 {
                        TemplateScope::Widget
                    } else {
                        TemplateScope::Full
                    },
                    n == 1,
                    if n == 2 { 0 } else { 50_000 },
                )
            })
            .collect();
        library.update(cx, |library, cx| library.set(Ok(packs), cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("pack-t1").is_some());
        assert!(cx.debug_bounds("pack-t10").is_none(), "nine at a time");
        assert!(
            cx.debug_bounds("pack-detail").is_some(),
            "the first pack is selected"
        );
        let more = cx.debug_bounds("show-more").unwrap();
        cx.simulate_click(more.center(), Modifiers::none());
        assert!(cx.debug_bounds("pack-t10").is_some());

        // Single overlays only: 3, 6, 9 and 12.
        let widgets = cx.debug_bounds("filter-widget").unwrap();
        cx.simulate_click(widgets.center(), Modifiers::none());
        assert!(cx.debug_bounds("pack-t3").is_some());
        assert!(cx.debug_bounds("pack-t1").is_none());

        // A search nothing matches offers to clear it.
        let all = cx.debug_bounds("filter-all").unwrap();
        cx.simulate_click(all.center(), Modifiers::none());
        let search = cx.debug_bounds("overlays-search").unwrap();
        cx.simulate_click(search.center(), Modifiers::none());
        cx.simulate_input("nothing like this");
        assert!(cx.debug_bounds("empty-state").is_some());
        let clear = cx.debug_bounds("clear").unwrap();
        cx.simulate_click(clear.center(), Modifiers::none());
        assert!(
            cx.debug_bounds("pack-t1").is_some(),
            "clearing brings the catalogue back"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn says_what_went_wrong_and_lets_the_user_try_again(cx: &mut TestAppContext) {
        let (library, cx, dir) = open(cx, "overlays-errors");
        library.update(cx, |library, cx| {
            library.set(Err(ApiError::Unavailable(ServiceError::TipggSignedOut)), cx)
        });
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("error-state").is_some(),
            "no TipGG answer reads as offline"
        );
        assert!(cx.debug_bounds("retry").is_some());
        library.update(cx, |library, cx| {
            library.set(
                Err(ApiError::Unavailable(ServiceError::TipggFeatureUnavailable)),
                cx,
            )
        });
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("retry").is_none(),
            "asking again would get the same answer"
        );
        library.update(cx, |library, cx| library.set(Ok(vec![]), cx));
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("empty-state").is_some(),
            "an empty catalogue"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn a_pack_is_chosen_from_the_keyboard(cx: &mut TestAppContext) {
        let (library, cx, dir) = open(cx, "overlays-keys");
        let packs: Vec<_> = (1..=3)
            .map(|n| template(n, TemplateScope::Full, false, 50_000))
            .collect();
        library.update(cx, |library, cx| library.set(Ok(packs), cx));
        cx.run_until_parked();
        // A click focuses the card; the keyboard then chooses it again after the selection moved.
        let card = cx.debug_bounds("pack-t2").expect("pack 2");
        cx.simulate_click(card.center(), Modifiers::none());
        library.update(cx, |library, _| library.selected = Some("t1".into()));
        cx.simulate_keystrokes("enter");
        assert_eq!(
            library.read_with(cx, |library, _| library.selected.clone()),
            Some("t2".into())
        );
        library.update(cx, |library, _| library.selected = Some("t1".into()));
        cx.simulate_keystrokes("space");
        assert_eq!(
            library.read_with(cx, |library, _| library.selected.clone()),
            Some("t2".into())
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn the_action_says_buy_for_a_pack_not_owned_and_open_for_one_that_is(cx: &mut TestAppContext) {
        let (library, cx, dir) = open(cx, "overlays-cta");
        let packs = vec![
            template(1, TemplateScope::Full, false, 50_000),
            template(2, TemplateScope::Full, true, 50_000),
        ];
        library.update(cx, |library, cx| library.set(Ok(packs), cx));
        cx.run_until_parked();
        library.update(cx, |library, cx| {
            library.selected = Some("t1".into());
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("buy-pack").is_some());
        assert!(cx.debug_bounds("open-studio").is_none());
        library.update(cx, |library, cx| {
            library.selected = Some("t2".into());
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("open-studio").is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn signing_in_asks_for_the_catalogue_again(cx: &mut TestAppContext) {
        let (library, cx, dir) = open(cx, "overlays-sign-in");
        library.update(cx, |library, cx| {
            library.set(Err(ApiError::Unavailable(ServiceError::TipggSignedOut)), cx)
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("error-state").is_some());
        let session = cx.update(|_, cx| TipggSession::global(cx));
        session.update(cx, |session, cx| {
            session.account = Some(TipggAccount {
                status: AccountStatus::SignedIn,
                handle: Some("raka".into()),
                display_name: None,
                page_url: None,
                page_published: false,
                pairing: None,
                sign_in_failure: None,
                offline: false,
            });
            cx.notify();
        });
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("error-state").is_none(),
            "the failed answer from before the sign-in is dropped"
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
