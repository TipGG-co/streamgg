//! The shapes an item can have, as the source menu and the properties dialog offer them, and the
//! dialog's card for them: the shape, its corners, its feathered edge and its border.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, Context, InteractiveElement as _, IntoElement, ParentElement, SharedString,
    Styled, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::color_picker::ColorPicker;
use gpui_component::input::NumberInput;
use gpui_component::searchable_list::SearchableListItem;
use gpui_component::select::Select;
use gpui_component::slider::Slider;
use gpui_component::{Icon, h_flex, v_flex};
use streamgg_engine::Shape;

use super::{Field, PropertiesPanel, card, card_body, note, number, row};
use crate::components::icon;
use crate::i18n::t;
use crate::theme::{CONTROL_HEIGHT, Palette};

/// The corner radius an item gets with [`Form::Rounded`], in canvas pixels, when it had none.
const ROUNDED: f64 = 32.;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Form {
    Original,
    Rounded,
    Circle,
}

impl Form {
    pub const ALL: [Self; 3] = [Self::Original, Self::Rounded, Self::Circle];

    pub fn of(shape: &Shape) -> Self {
        if shape.circle {
            Self::Circle
        } else if shape.radii().iter().any(|radius| *radius > 0.) {
            Self::Rounded
        } else {
            Self::Original
        }
    }

    /// `shape` in this form, with its border and edge as they were. A circle keeps the corners it
    /// had for when it is a rectangle again.
    pub fn applied_to(self, shape: Shape) -> Shape {
        let square = Shape {
            circle: false,
            corner_radius: 0.,
            corners: None,
            ..shape
        };
        let angular = Shape {
            circle: false,
            ..shape
        };
        match self {
            Self::Original => square,
            Self::Rounded if Self::of(&angular) == Self::Rounded => angular,
            Self::Rounded => Shape {
                corner_radius: ROUNDED,
                ..square
            },
            Self::Circle => Shape {
                circle: true,
                ..shape
            },
        }
    }

    pub fn label(self, cx: &App) -> SharedString {
        t(
            cx,
            match self {
                Self::Original => "studio.menu.rectangle",
                Self::Rounded => "studio.menu.rounded",
                Self::Circle => "studio.menu.circle",
            },
        )
    }

    pub fn icon(self) -> &'static str {
        match self {
            Self::Original => "shape-square",
            Self::Rounded => "shape-rounded",
            Self::Circle => "shape-circle",
        }
    }
}

/// A form in the dialog's list: its picture and its name.
#[derive(Clone)]
pub(super) struct FormChoice {
    pub form: Form,
    pub label: SharedString,
}

impl FormChoice {
    fn drawn(&self) -> gpui::Div {
        h_flex()
            .gap(px(10.))
            .child(icon(self.form.icon(), 20.))
            .child(self.label.clone())
    }
}

impl SearchableListItem for FormChoice {
    type Value = Form;

    fn title(&self) -> SharedString {
        self.label.clone()
    }

    fn display_title(&self) -> Option<AnyElement> {
        Some(self.drawn().into_any_element())
    }

    fn render(&self, _: &mut Window, _: &mut App) -> impl IntoElement {
        self.drawn()
    }

    fn value(&self) -> &Form {
        &self.form
    }
}

/// What `field` shows of `shape`; `None` for a field that is not about the shape.
fn shown(field: Field, shape: &Shape) -> Option<f64> {
    Some(match field {
        Field::CornerRadius => shape.corner_radius,
        Field::Corner(corner) => shape.radii()[corner],
        Field::BorderWidth => shape.border_width,
        Field::Feather => shape.feather,
        _ => return None,
    })
}

/// The fields about the shape, with what they show of it.
pub(super) fn fields(shape: &Shape) -> Vec<(Field, f64)> {
    let corners = (0..4).map(Field::Corner);
    let all = [Field::CornerRadius, Field::BorderWidth, Field::Feather]
        .into_iter()
        .chain(corners);
    all.filter_map(|field| Some((field, shown(field, shape)?)))
        .collect()
}

impl PropertiesPanel {
    /// Changes the shape from a control that is not a field, and has the fields follow it.
    pub(super) fn reshape(
        &mut self,
        change: impl FnOnce(&mut Shape),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(mut shape) = self.item(cx).map(|item| item.shape) else {
            return;
        };
        change(&mut shape);
        if !self.apply_shape(cx, |now| *now = shape) {
            return;
        }
        for field in &mut self.controls.numbers {
            if let Some(value) = shown(field.field, &shape)
                && field.sent != value
            {
                field.sent = value;
                field.state.update(cx, |state, cx| {
                    state.set_value(number(value), window, cx);
                });
            }
        }
    }

    /// The radius of every corner, or of each by itself, and the button that switches between them.
    fn corners(&self, shape: &Shape, cx: &Context<Self>) -> gpui::Div {
        let p = Palette::global(cx);
        let sh = |key: &str| t(cx, &format!("studio.properties.shape.{key}"));
        let field = |which, key: &str| self.field(which, sh(key), Some("px"), false, cx);
        let each = shape.corners.is_some();
        let fields = if each {
            let pair = |left, right| h_flex().gap(px(12.)).children(left).children(right);
            v_flex()
                .gap(px(8.))
                .child(pair(
                    field(Field::Corner(0), "topLeft"),
                    field(Field::Corner(1), "topRight"),
                ))
                .child(pair(
                    field(Field::Corner(3), "bottomLeft"),
                    field(Field::Corner(2), "bottomRight"),
                ))
        } else {
            div().children(field(Field::CornerRadius, "radius"))
        };
        let toggle = Button::new("shape-corners")
            .debug_selector(|| "shape-corners".into())
            .ghost()
            .icon(Icon::empty().path("icons/corners.svg"))
            .tooltip(sh("corners"))
            .accessibility_label(sh("corners"))
            .aria_selected(each)
            .size(px(CONTROL_HEIGHT))
            // The frame says it is on without colour.
            .when(each, |this| this.border_2().border_color(p.accent))
            .on_click(cx.listener(|panel, _, window, cx| {
                let split = |shape: &mut Shape| match shape.corners.take() {
                    Some([first, ..]) => shape.corner_radius = first,
                    None => shape.corners = Some(shape.radii()),
                };
                panel.reshape(split, window, cx);
            }));
        h_flex()
            .items_end()
            .gap(px(12.))
            .child(fields.flex_1().min_w_0())
            .child(toggle)
    }

    pub(super) fn shape(&self, cx: &Context<Self>) -> gpui::Div {
        let shape = self.item(cx).map(|item| item.shape).unwrap_or_default();
        let sh = |key: &str| t(cx, &format!("studio.properties.shape.{key}"));
        let forms = Select::new(&self.controls.form)
            .min_h(px(CONTROL_HEIGHT))
            .accessibility_label(sh("title"));
        let mut numbers = self.controls.numbers.iter();
        let feather = numbers.find(|each| each.field == Field::Feather);
        let feather = feather.map(|feather| {
            let label = sh("feather");
            let slider = Slider::new(&self.controls.feather)
                .horizontal()
                .accessibility_label(label.clone());
            let exact = NumberInput::new(&feather.state)
                .accessibility_label(label.clone())
                .h(px(CONTROL_HEIGHT));
            let both = h_flex()
                .gap(px(16.))
                .child(
                    div()
                        .debug_selector(|| "feather-slider".into())
                        .flex_1()
                        .min_w(px(96.))
                        .child(slider),
                )
                .child(
                    div()
                        .debug_selector(|| "field-Feather".into())
                        .flex_none()
                        .w(px(132.))
                        .child(exact),
                );
            row(label, both, cx)
        });
        card(sh("title"), false, cx).child(
            card_body()
                .child(div().debug_selector(|| "shape-form".into()).child(forms))
                .when(Form::of(&shape) == Form::Rounded, |this| {
                    this.child(self.corners(&shape, cx))
                })
                .children(feather)
                .children(self.field(Field::BorderWidth, sh("border"), Some("px"), false, cx))
                .child(
                    div().debug_selector(|| "shape-border-color".into()).child(
                        ColorPicker::new(&self.controls.border)
                            .label(sh("borderColor"))
                            .accessibility_label(sh("borderColor")),
                    ),
                )
                .child(note(sh("note"), cx)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_form_keeps_the_border_and_a_circle_its_corners() {
        let shape = Shape {
            corners: Some([8., 0., 0., 0.]),
            border_width: 3.,
            feather: 20.,
            ..Shape::default()
        };
        assert_eq!(Form::of(&shape), Form::Rounded);
        let circle = Form::Circle.applied_to(shape);
        assert_eq!(Form::of(&circle), Form::Circle);
        assert_eq!(Form::Rounded.applied_to(circle), shape);
        let square = Form::Original.applied_to(circle);
        assert_eq!(Form::of(&square), Form::Original);
        assert_eq!((square.border_width, square.feather), (3., 20.));
        assert_eq!(Form::Rounded.applied_to(square).corner_radius, ROUNDED);
    }
}
