use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
    rc::Rc,
};

use anyhow::{Context, Result};
use async_trait::async_trait;
use macroquad::prelude::*;
use phire::{
    core::{MSRenderTarget, ResourcePack},
    ext::SafeTexture,
    fs::FileSystem,
    scene::{BasicPlayer, GameMode, GameScene, LoadingScene, Main},
    time::TimeManager,
    ui::{FontArc, TextPainter},
};

use phi_recorder_core::{
    calculate_timeline, ChartInfo, JobControl, RenderConfig, ResourceRoots, TimingConstants,
};
use phi_recorder_protocol::RenderRequestPayload;

use crate::{audio::AudioPlan, encoder::VideoEncoderPlan, ffmpeg_writer::AudioInput};

/// Wraps the chart filesystem so that an empty `extra.json`/`extra1.json` is
/// treated as missing: RPE 1.7.0 exports a zero-byte extra file when the chart
/// has no extras, and phire would otherwise fail to parse the empty JSON.
struct EmptyExtraFileSystem(Box<dyn FileSystem + 'static>);

#[async_trait]
impl FileSystem for EmptyExtraFileSystem {
    async fn load_file(&mut self, path: &str) -> Result<Vec<u8>> {
        let bytes = self.0.load_file(path).await?;
        if matches!(path, "extra.json" | "extra1.json") && bytes.is_empty() {
            anyhow::bail!("empty extra file, treated as missing");
        }
        Ok(bytes)
    }

    async fn exists(&mut self, path: &str) -> Result<bool> {
        self.0.exists(path).await
    }

    fn list_root(&self) -> Result<Vec<String>> {
        self.0.list_root()
    }

    fn clone_box(&self) -> Box<dyn FileSystem> {
        Box::new(EmptyExtraFileSystem(self.0.clone_box()))
    }

    fn as_any(&mut self) -> &mut dyn std::any::Any {
        self.0.as_any()
    }
}

pub struct PreparedFrameRenderer {
    main: Main,
    target: Rc<MSRenderTarget>,
    /// 当前场景是否渲染在多重采样目标上；为 true 时每帧末需要 blit 到输出目标。
    msaa: Rc<Cell<bool>>,
    render_loading: bool,
    time: Rc<RefCell<f64>>,
    painter: TextPainter,
    audio_plan: AudioPlan,
    encoder_plan: VideoEncoderPlan,
    width: u32,
    height: u32,
    fps: u32,
}

/// 按场景进入顺序选择渲染目标，与上游 Phi-Recorder 保持一致：
/// 第 1、3 个进入的场景渲染到多重采样目标（需要 blit），其余直接渲染到输出目标。
/// 无加载画面时依次为 游戏、结算；有加载画面时依次为 加载、游戏、结算。
fn scene_uses_msaa_target(scene_index: u32) -> bool {
    matches!(scene_index, 1 | 3)
}

/// 读取并解码玩家头像。头像只是装饰：文件不存在、无法解码时返回 None，
/// 由游戏使用默认头像，同时打印原因便于排查，不让渲染失败。
fn load_player_avatar(path: Option<&Path>) -> Option<SafeTexture> {
    let path = path?;
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) => {
            eprintln!(
                "renderer-host: read player avatar {}: {error}, using default avatar",
                path.display()
            );
            return None;
        }
    };
    // 先用 image 解码，失败时返回错误；Texture2D::from_file_with_format 遇到坏图会 panic
    match decode_avatar_image(&bytes) {
        Ok(image) => Some(SafeTexture::from(image)),
        Err(error) => {
            eprintln!(
                "renderer-host: decode player avatar {}: {error}, using default avatar",
                path.display()
            );
            None
        }
    }
}

/// 解码头像并返回其原始尺寸；与 `load_player_avatar` 共用同一套解码逻辑，便于在没有图形环境时测试。
fn decode_avatar_image(bytes: &[u8]) -> Result<image::DynamicImage, image::ImageError> {
    image::load_from_memory(bytes)
}

impl PreparedFrameRenderer {
    pub async fn prepare(
        request: &RenderRequestPayload,
        control: &JobControl,
    ) -> Result<(Self, f64, u32, u64)> {
        if control.is_cancel_requested() {
            anyhow::bail!("render canceled");
        }

        let roots = ResourceRoots {
            assets_dir: PathBuf::from(&request.resource_roots.assets_dir),
            fonts_dir: PathBuf::from(&request.resource_roots.fonts_dir),
            resource_pack_dir: PathBuf::from(&request.resource_roots.resource_pack_dir),
            ffmpeg_path: PathBuf::from(&request.resource_roots.ffmpeg_path),
            temp_dir: PathBuf::from(&request.resource_roots.temp_dir),
            renderer_host_path: PathBuf::from(&request.resource_roots.renderer_host_path),
        };
        roots.validate().map_err(|error| anyhow::anyhow!(error))?;

        let config: RenderConfig =
            serde_json::from_str(&request.render_config_json).context("invalid render config")?;
        config.validate().map_err(|error| anyhow::anyhow!(error))?;
        let mut phire_config = config.to_phire_config();
        phire_config.mods = phire::config::Mods::AUTOPLAY;

        macroquad::file::set_pc_assets_folder(&roots.assets_dir.to_string_lossy());
        let mut filesystem: Box<dyn FileSystem> = Box::new(EmptyExtraFileSystem(
            phire::fs::fs_from_file(PathBuf::from(&request.chart_path).as_path())?,
        ));
        let info = if let Some(info_json) = &request.chart_info_json {
            serde_json::from_str::<ChartInfo>(info_json).context("invalid chart info")?
        } else {
            phire::fs::load_info(filesystem.as_mut()).await?.into()
        };
        let info: phire::info::ChartInfo = info.into();
        if control.is_cancel_requested() {
            anyhow::bail!("render canceled");
        }

        let (chart, format) = GameScene::load_chart(filesystem.as_mut(), &info, &phire_config)
            .await
            .context("load chart")?;
        let resource_pack_path = phire_config
            .res_pack_path
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| roots.resource_pack_dir.clone());
        let resource_pack = ResourcePack::from_path(Some(&resource_pack_path))
            .await
            .context("load resource pack")?;
        let music_data = filesystem.load_file(&info.music).await?;
        let music = sasa::AudioClip::new(music_data).context("decode music")?;
        let music_length = music.length();
        let music_sample_rate = music.sample_rate();
        let timeline = calculate_timeline(
            &config,
            chart.offset,
            info.offset,
            music_length,
            TimingConstants::phire_defaults(),
        )
        .map_err(|error| anyhow::anyhow!(error))?;
        let encoder_plan = crate::encoder::plan_video_encoder(&roots.ffmpeg_path, &config);
        let audio_plan = crate::audio::build_audio_plan(
            &config,
            &chart,
            &music,
            &resource_pack,
            &timeline,
            &roots.temp_dir,
            &encoder_plan.encoder,
            encoder_plan.bitrate_control,
        )?;

        let fonts = vec![FontArc::try_from_vec(
            macroquad::file::load_file("font.ttf").await?,
        )?];
        let painter = TextPainter::new(fonts);
        let player = BasicPlayer {
            avatar: load_player_avatar(config.player_avatar.as_deref()),
            id: 0,
            rks: config.player_rks,
        };
        let target = Rc::new(MSRenderTarget::new(
            (config.resolution.width, config.resolution.height),
            config.sample_count,
        ));
        let time = Rc::new(RefCell::new(0.0));
        let time_manager = TimeManager::manual({
            let time = Rc::clone(&time);
            Box::new(move || *time.borrow())
        });
        let msaa = Rc::new(Cell::new(false));
        let target_chooser = {
            let target = Rc::clone(&target);
            let msaa = Rc::clone(&msaa);
            let mut scene_index = 0u32;
            move || {
                scene_index += 1;
                if scene_uses_msaa_target(scene_index) {
                    msaa.set(true);
                    Some(target.input())
                } else {
                    msaa.set(false);
                    Some(target.output())
                }
            }
        };
        let mut main = if config.render_loading {
            // 渲染加载画面时由 LoadingScene 负责加载背景，并在结束后切换到游戏场景，
            // 这样画面时间线才能与音频中预留的加载时长一致。
            let scene = LoadingScene::new(
                Some((chart, format)),
                GameMode::Normal,
                info,
                &phire_config,
                filesystem,
                Some(player),
                None,
                None,
                None,
            )
            .await?;
            Main::new(Box::new(scene), time_manager, target_chooser).await?
        } else {
            let (illustration, background) = LoadingScene::load_background(
                &mut filesystem,
                &phire_config,
                &info.illustration,
            )
            .await
            .unwrap_or_else(|_| {
                let black = Texture2D::from_rgba8(1, 1, &[0, 0, 0, 255]);
                (black.clone(), black)
            });
            let scene = GameScene::new(
                Some((chart, format)),
                GameMode::Normal,
                info,
                phire_config,
                filesystem,
                Some(player),
                background.into(),
                illustration.into(),
                None,
                None,
                None,
            )
            .await?;
            Main::new(Box::new(scene), time_manager, target_chooser).await?
        };
        main.top_level = false;
        main.viewport = Some((
            0,
            0,
            config.resolution.width as i32,
            config.resolution.height as i32,
        ));
        Ok((
            Self {
                main,
                target,
                msaa,
                render_loading: config.render_loading,
                time,
                painter,
                audio_plan,
                encoder_plan,
                width: config.resolution.width,
                height: config.resolution.height,
                fps: config.fps,
            },
            music_length,
            music_sample_rate,
            timeline.video_frames,
        ))
    }

    pub fn render_one_frame(&mut self, time_seconds: f64) -> Result<()> {
        *self.time.borrow_mut() = time_seconds.max(0.0);
        let mut gl = unsafe { get_internal_gl() };
        gl.quad_gl
            .render_pass(Some(self.target.output().render_pass.raw_miniquad_id()));
        self.main.update()?;
        self.main.render(&mut self.painter)?;
        if self.render_loading && time_seconds <= LoadingScene::TOTAL_TIME {
            // 与上游一致：加载画面期间追加一次空绘制，确保批次被提交
            draw_rectangle(0., 0., 0., 0., Color::default());
        }
        gl.flush();
        // 只有渲染在多重采样目标上的场景才需要 blit；结算画面直接画在输出目标上，
        // 此时再 blit 会用输入目标里的旧内容覆盖它
        if self.msaa.get() {
            self.target.blit();
        }
        Ok(())
    }

    pub fn output_size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn fps(&self) -> u32 {
        self.fps
    }

    pub fn output_texture(&self) -> Texture2D {
        self.target.output().texture
    }

    pub fn audio_inputs(&self) -> &[AudioInput] {
        self.audio_plan.inputs()
    }

    pub fn output_args(&self) -> &[String] {
        self.audio_plan.output_args()
    }

    pub fn encoder_plan(&self) -> &VideoEncoderPlan {
        &self.encoder_plan
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png_bytes(width: u32, height: u32) -> Vec<u8> {
        let image = image::RgbaImage::from_pixel(width, height, image::Rgba([10, 20, 30, 255]));
        let mut out = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut out, image::ImageOutputFormat::Png)
            .unwrap();
        out.into_inner()
    }

    #[test]
    fn decodes_png_avatar_with_original_size() {
        let image = decode_avatar_image(&png_bytes(8, 6)).unwrap();
        assert_eq!((image.width(), image.height()), (8, 6));
    }

    #[test]
    fn decodes_avatar_regardless_of_missing_file_extension() {
        // Worker 把头像保存为没有后缀的 "avatar" 文件，格式必须靠内容识别
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("avatar");
        std::fs::write(&path, png_bytes(4, 4)).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert!(decode_avatar_image(&bytes).is_ok());
    }

    #[test]
    fn corrupt_avatar_fails_to_decode_instead_of_panicking() {
        assert!(decode_avatar_image(b"definitely not an image").is_err());
    }

    #[test]
    fn missing_avatar_path_yields_no_avatar() {
        assert!(load_player_avatar(None).is_none());
        assert!(load_player_avatar(Some(Path::new("Z:/definitely/missing/avatar"))).is_none());
    }
}
