//! Join and room profile editor. The draft is private until Save.
use super::LoopcastApp;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{ActiveTheme, Disableable, Sizable, WindowExt, h_flex, notification::Notification, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use loopcast_core::room::Command;
use std::sync::Arc;

pub(super) struct ProfileEditor {
    app: WeakEntity<LoopcastApp>,
    pub(super) name: Entity<InputState>,
    data: String,
    photo: Option<Arc<RenderImage>>,
    choosing_photo: bool,
    focus: bool,
}

impl LoopcastApp {
    pub(super) fn open_profile(&self, window: &mut Window, cx: &mut Context<Self>) -> Entity<ProfileEditor> {
        let app = cx.entity().downgrade();
        let view = cx.new(|cx: &mut Context<ProfileEditor>| {
            let name = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("朋友们看到的名字")
                    .default_value(self.settings.display_name.clone())
            });
            cx.subscribe_in(&name, window, |this, _, event: &InputEvent, w, cx| match event {
                InputEvent::PressEnter { .. } => this.save(w, cx),
                InputEvent::Change => cx.notify(),
                _ => {}
            })
            .detach();
            cx.on_release_in(window, |this, w, _| this.clear_photo(w)).detach();
            ProfileEditor {
                app,
                name,
                data: self.settings.photo.clone(),
                photo: photo_image(&self.settings.photo),
                choosing_photo: false,
                focus: true,
            }
        });
        let editor = view.clone();
        window.open_dialog(cx, move |d, _, _| {
            d.title("编辑个人资料")
                .w(px(400.))
                .child(editor.clone())
                .on_ok(|_, _, _| false)
        });
        view
    }
}

impl ProfileEditor {
    fn clear_photo(&mut self, w: &mut Window) {
        if let Some(image) = self.photo.take() {
            let _ = w.drop_image(image);
        }
        self.data.clear();
    }

    pub(super) fn save(&self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.name.read(cx).value().trim().to_owned();
        if self.choosing_photo || name_error(&name).is_some() {
            return;
        }
        let _ = self.app.update(cx, |app, cx| {
            if app.settings.display_name == name && app.settings.photo == self.data {
                return;
            }
            app.settings.display_name = name.clone();
            if app.settings.photo != self.data {
                app.settings.photo.clone_from(&self.data);
                if let Some(old) = app.join_photo.take() {
                    let _ = window.drop_image(old);
                }
                app.join_photo = photo_image(&self.data);
            }
            app.client.send(Command::SetProfile {
                name,
                photo: self.data.as_str().into(),
            });
            app.save_settings(cx);
            cx.notify();
        });
        window.close_dialog(cx);
    }

    fn choose_photo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.choosing_photo = true;
        cx.notify();
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("选择头像".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = match picker.await {
                Ok(Ok(Some(paths))) if !paths.is_empty() => {
                    Some(cx.background_spawn(async move { load_photo(&paths[0]) }).await)
                }
                Ok(Ok(_)) => None,
                _ => Some(None),
            };
            let _ = this.update_in(cx, |this, window, cx| {
                this.choosing_photo = false;
                match result {
                    Some(Some(data)) => {
                        if let Some(image) = this.photo.take() {
                            let _ = window.drop_image(image);
                        }
                        this.photo = photo_image(&data);
                        this.data = data;
                    }
                    Some(None) => window.push_notification(
                        Notification::error("无法读取头像，请选择 10 MB 以内的 PNG、JPEG 或 WebP 图片"),
                        cx,
                    ),
                    None => (),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for ProfileEditor {
    fn render(&mut self, w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.focus) {
            self.name.update(cx, |i, cx| i.focus(w, cx));
        }
        let name = self.name.read(cx).value();
        let error = name_error(&name);
        let legacy = self.app.upgrade().is_some_and(|a| {
            let state = &a.read(cx).state;
            state.in_room() && !state.profiles
        });
        let t = cx.theme().clone();
        v_flex()
            .gap_3()
            .child(
                v_flex()
                    .items_center()
                    .gap_2()
                    .child(super::widgets::face(name.trim(), self.photo.as_ref(), px(76.)))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("choose-photo")
                                    .small()
                                    .label(if self.photo.is_some() {
                                        "更换图片"
                                    } else {
                                        "选择图片"
                                    })
                                    .loading(self.choosing_photo)
                                    .disabled(self.choosing_photo)
                                    .on_click(cx.listener(|this, _, w, cx| this.choose_photo(w, cx))),
                            )
                            .when(self.photo.is_some(), |d| {
                                d.child(
                                    Button::new("remove-photo")
                                        .small()
                                        .ghost()
                                        .label("移除图片")
                                        .disabled(self.choosing_photo)
                                        .on_click(cx.listener(|this, _, w, cx| {
                                            this.clear_photo(w);
                                            cx.notify();
                                        })),
                                )
                            }),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(t.muted_foreground)
                            .child("PNG、JPEG 或 WebP，最大 10 MB，居中裁剪"),
                    ),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_sm().child("昵称"))
                    .child(Input::new(&self.name))
                    .when_some(error, |d, e| d.child(div().text_xs().text_color(t.danger).child(e))),
            )
            .when(legacy, |d| {
                d.child(
                    div()
                        .text_xs()
                        .text_color(t.warning)
                        .child("当前中继不支持同步资料，昵称下次入房生效，头像仅自己可见。"),
                )
            })
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("cancel-profile")
                            .label("取消")
                            .on_click(|_, w, cx| w.close_dialog(cx)),
                    )
                    .child(
                        Button::new("save-profile")
                            .primary()
                            .label("保存")
                            .disabled(error.is_some() || self.choosing_photo)
                            .on_click(cx.listener(|this, _, w, cx| this.save(w, cx))),
                    ),
            )
    }
}

pub(super) fn name_error(name: &str) -> Option<&'static str> {
    if name.trim().is_empty() {
        Some("请填写昵称")
    } else if name.trim().chars().any(char::is_control) {
        Some("昵称不能包含控制字符")
    } else if name.trim().len() > loopcast_core::quic::MAX_DISPLAY_NAME_BYTES {
        Some("昵称过长，请缩短")
    } else {
        None
    }
}

fn load_photo(path: &std::path::Path) -> Option<String> {
    use std::io::Read;
    const MAX: u64 = 10 * 1024 * 1024;
    let mut data = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX + 1)
        .read_to_end(&mut data)
        .ok()?;
    if data.len() as u64 > MAX {
        return None;
    }
    decode_photo(&data)
}

fn decode_photo(data: &[u8]) -> Option<String> {
    use image::ImageDecoder;
    use loopcast_core::quic::AVATAR_SIDE as SIDE;
    use std::fmt::Write;
    let mut reader = image::ImageReader::new(std::io::Cursor::new(data))
        .with_guessed_format()
        .ok()?;
    if !matches!(
        reader.format()?,
        image::ImageFormat::Png | image::ImageFormat::Jpeg | image::ImageFormat::WebP
    ) {
        return None;
    }
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().ok()?;
    if decoder.total_bytes() > 128 * 1024 * 1024 {
        return None;
    }
    let orientation = decoder.orientation().ok()?;
    let mut image = image::DynamicImage::from_decoder(decoder).ok()?;
    image.apply_orientation(orientation);
    let side = image.width().min(image.height());
    let square = image
        .crop_imm((image.width() - side) / 2, (image.height() - side) / 2, side, side)
        .resize_exact(SIDE, SIDE, image::imageops::FilterType::Triangle)
        .into_rgba8();
    let mut out = String::with_capacity((SIDE * SIDE * 8) as usize);
    for pixel in square.pixels() {
        let [r, g, b, a] = pixel.0;
        write!(out, "{b:02x}{g:02x}{r:02x}{a:02x}").ok()?;
    }
    Some(out)
}

pub(super) fn photo_image(data: &str) -> Option<std::sync::Arc<RenderImage>> {
    use loopcast_core::quic::{AVATAR_SIDE as SIDE, valid_photo};
    if data.is_empty() || !valid_photo(data) {
        return None;
    }
    let pixels = (0..data.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&data[i..i + 2], 16))
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    let image = image::RgbaImage::from_raw(SIDE, SIDE, pixels)?;
    Some(std::sync::Arc::new(RenderImage::new([image::Frame::new(image)])))
}

#[cfg(test)]
mod tests {
    #[test]
    fn photo_crop_preserves_color_and_rejects_malformed_input() {
        let mut src = image::RgbaImage::from_pixel(240, 80, image::Rgba([0, 0, 0, 255]));
        for (x, _, pixel) in src.enumerate_pixels_mut() {
            if (80..160).contains(&x) {
                *pixel = image::Rgba([255, 128, 0, 255]);
            }
        }
        let mut png = std::io::Cursor::new(Vec::new());
        src.write_to(&mut png, image::ImageFormat::Png).unwrap();
        let data = super::decode_photo(png.get_ref()).unwrap();
        assert!(data == "0080ffff".repeat(80 * 80));
        assert!(super::photo_image(&data).is_some());
        assert!(super::photo_image(&data[1..]).is_none());
        assert!(super::decode_photo(b"invalid").is_none());
    }
}
