//! 段评渲染与媒体预取。
//!
//! 包含段落评论的缓存加载、评论媒体（头像/图片）预取、评论页 XHTML 渲染。

#[cfg(feature = "official-api")]
use std::collections::{HashMap, HashSet};
#[cfg(feature = "official-api")]
use std::fs;
#[cfg(feature = "official-api")]
use std::path::Path;

#[cfg(feature = "official-api")]
use crossbeam_channel as channel;
#[cfg(feature = "official-api")]
use time::{OffsetDateTime, macros::offset};
#[cfg(feature = "official-api")]
use tomato_novel_official_api::{ReviewItem, ReviewResponse};
#[cfg(feature = "official-api")]
use tracing::{debug, info};

#[cfg(feature = "official-api")]
use crate::base_system::context::Config;

#[cfg(feature = "official-api")]
use super::book_manager::BookManager;
#[cfg(feature = "official-api")]
use super::epub_generator::EpubGenerator;
#[cfg(feature = "official-api")]
use super::html_utils::escape_html;
#[cfg(feature = "official-api")]
use super::image_utils::{ensure_cached_image, sha1_hex};
#[cfg(feature = "official-api")]
use super::segment_shared::SegmentCommentsChapterCache;
#[cfg(feature = "official-api")]
use super::segment_utils;

// ── 缓存加载 ────────────────────────────────────────────────────

#[cfg(feature = "official-api")]
pub(crate) fn load_segment_comments_cache(
    manager: &BookManager,
    chapter_id: &str,
) -> Option<SegmentCommentsChapterCache> {
    let dir = manager.book_folder().join("segment_comments");
    if !std::fs::symlink_metadata(&dir).ok()?.is_dir() {
        return None;
    }
    let path = super::segment_shared::chapter_cache_path(&dir, chapter_id).ok()?;
    if !std::fs::symlink_metadata(&path).ok()?.is_file() {
        return None;
    }
    let bytes = std::fs::read(&path).ok()?;
    serde_json::from_slice::<SegmentCommentsChapterCache>(&bytes).ok()
}

// ── 评论媒体预取 ────────────────────────────────────────────────

#[cfg(feature = "official-api")]
pub(crate) fn prefetch_comment_media(
    cfg: &Config,
    per_para: &[(i32, ReviewResponse)],
    images_dir: &Path,
) {
    if !(cfg.download_comment_images || cfg.download_comment_avatars) {
        return;
    }

    let mut urls: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for (_para_idx, resp) in per_para {
        for item in &resp.reviews {
            if cfg.download_comment_avatars
                && let Some(url) = item.user.avatar.as_deref()
            {
                let u = url.trim();
                if !u.is_empty() && seen.insert(u.to_string()) {
                    urls.push(u.to_string());
                }
            }
            if cfg.download_comment_images {
                for img in &item.images {
                    let u = img.url.trim();
                    if !u.is_empty() && seen.insert(u.to_string()) {
                        urls.push(u.to_string());
                    }
                }
            }
        }
    }

    if urls.is_empty() {
        return;
    }

    // Respect per-chapter cap (0 means no cap).
    if cfg.media_limit_per_chapter > 0 {
        urls.truncate(cfg.media_limit_per_chapter);
    }

    let workers = cfg.media_download_workers.clamp(1, 64);
    let worker_count = workers.min(urls.len().max(1));
    if worker_count <= 1 {
        for u in urls {
            let _ = ensure_cached_image(cfg, &u, images_dir);
        }
        return;
    }

    let (tx, rx) = channel::unbounded::<String>();
    for u in urls {
        let _ = tx.send(u);
    }
    drop(tx);

    let mut handles = Vec::with_capacity(worker_count);
    for _ in 0..worker_count {
        let rx = rx.clone();
        let images_dir = images_dir.to_path_buf();
        let cfg = cfg.clone();
        handles.push(std::thread::spawn(move || {
            for u in rx.iter() {
                let _ = ensure_cached_image(&cfg, &u, &images_dir);
            }
        }));
    }
    for h in handles {
        let _ = h.join();
    }
}

// ── 段评页面渲染 ────────────────────────────────────────────────

#[cfg(feature = "official-api")]
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_segment_comment_page(
    chapter_title: &str,
    chapter_file: &str,
    chapter_html: &str,
    per_para: &[(i32, ReviewResponse)],
    cfg: &Config,
    resources_added: &mut HashSet<String>,
    images_dir: &Path,
    epub: &mut EpubGenerator,
) -> String {
    let mut comments = CommentRenderer::new(cfg, resources_added, images_dir, epub);

    let mut html = String::new();
    html.push_str(&format!("<h2>{} - 段评</h2>", escape_html(chapter_title)));

    for (para_idx, resp) in per_para {
        let idx_usize = (*para_idx).max(0) as usize;
        let snippet = resp
            .meta
            .para_content
            .as_deref()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| segment_utils::extract_para_snippet(chapter_html, idx_usize));
        let snippet = segment_utils::convert_bracket_emojis(&snippet);

        let disp_idx = idx_usize + 1;
        let cjk_idx = segment_utils::to_cjk_numeral(disp_idx as i32);
        let title_html = if !snippet.trim().is_empty() {
            format!(
                "<span class=\"para-title\"><span class=\"para-index\">{}、</span> <span class=\"para-src\">&quot;{}&quot;</span></span>",
                escape_html(&cjk_idx),
                escape_comment_text(snippet.trim())
            )
        } else {
            format!(
                "<span class=\"para-title\">第 {} 段</span>",
                escape_html(&disp_idx.to_string())
            )
        };
        html.push_str(&format!(
            "<h3 id=\"para-{}\">{}</h3>",
            idx_usize, title_html
        ));
        html.push_str(&format!(
            "<div class=\"back-to-chapter\"><a href=\"{}#p-{}\">↩ 回到正文</a></div>",
            escape_html(chapter_file),
            idx_usize
        ));

        html.push_str("<ol>");
        html.push_str(&comments.render_items(&resp.reviews, false));
        html.push_str("</ol>");
    }

    let top_n_cfg = cfg.segment_comments_top_n.max(1);
    html.push_str(&format!(
        "<p><small>仅展示每段前 {} 条评论（若有），实际总数以接口为准。</small></p>",
        top_n_cfg
    ));

    info!(
        target: "segment",
        chapter = %chapter_title,
        para_groups = per_para.len(),
        avatar_used = comments.avatar_used,
        image_used = comments.image_used,
        download_comment_avatars = cfg.download_comment_avatars,
        download_comment_images = cfg.download_comment_images,
        "segment comment page rendered"
    );

    html
}

#[cfg(feature = "official-api")]
#[allow(clippy::too_many_arguments)]
pub(super) fn render_segment_comment_footnotes(
    chapter_file: &str,
    chapter_html: &str,
    seg_counts: &serde_json::Map<String, serde_json::Value>,
    per_para: &[(i32, ReviewResponse)],
    cfg: &Config,
    resources_added: &mut HashSet<String>,
    images_dir: &Path,
    epub: &mut EpubGenerator,
) -> String {
    let by_index: HashMap<_, _> = per_para
        .iter()
        .filter_map(|(index, response)| Some((usize::try_from(*index).ok()?, response)))
        .collect();
    let mut comments = CommentRenderer::new(cfg, resources_added, images_dir, epub);
    let mut notes = String::new();
    let mut body = segment_utils::inject_paragraph_links(chapter_html, |index| {
        let response = by_index.get(&index)?;
        let items = comments.render_items(&response.reviews, true);
        if items.is_empty() {
            return None;
        }

        let count = segment_utils::segment_comment_count(seg_counts, index)
            .or_else(|| {
                u64::try_from(response.meta.total?)
                    .ok()
                    .filter(|total| *total > 0)
            })
            .unwrap_or(response.reviews.len() as u64);
        let note_id = format!("seg-footnote-{index}");
        notes.push_str(&format!(
            r#"<aside epub:type="footnote" role="doc-footnote" class="seg-footnote" id="{note_id}"><ol>{items}</ol></aside>"#
        ));
        Some(format!(
            r#" <a epub:type="noteref" role="doc-noteref" class="seg-popup-count" href="{chapter_file}#{note_id}" aria-label="{count} 条段评，查看已下载评论">{count}</a>"#
        ))
    });
    if notes.is_empty() {
        return super::html_utils::clean_epub_body(chapter_html);
    }
    body.push_str(&notes);
    body
}

#[cfg(feature = "official-api")]
struct CommentRenderer<'a> {
    cfg: &'a Config,
    resources_added: &'a mut HashSet<String>,
    images_dir: &'a Path,
    epub: &'a mut EpubGenerator,
    avatar_used: usize,
    image_used: usize,
}

#[cfg(feature = "official-api")]
impl<'a> CommentRenderer<'a> {
    fn new(
        cfg: &'a Config,
        resources_added: &'a mut HashSet<String>,
        images_dir: &'a Path,
        epub: &'a mut EpubGenerator,
    ) -> Self {
        Self {
            cfg,
            resources_added,
            images_dir,
            epub,
            avatar_used: 0,
            image_used: 0,
        }
    }

    fn render_items(&mut self, reviews: &[ReviewItem], popup: bool) -> String {
        let Self {
            cfg,
            resources_added,
            images_dir,
            epub,
            avatar_used,
            image_used,
        } = self;
        let mut ordered: Vec<_> = reviews.iter().collect();
        if cfg.segment_comments_sort_by_likes {
            ordered.sort_by_key(|item| std::cmp::Reverse(item.digg_count));
        }

        let mut html = String::new();
        for item in ordered {
            let user = item
                .user
                .name
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("匿名");
            let text = escape_comment_text(&segment_utils::convert_bracket_emojis(&item.text));
            let text = text.trim();
            if text.is_empty() {
                continue;
            }

            let mut avatar_html = String::new();
            if cfg.download_comment_avatars
                && let Some(url) = item.user.avatar.as_deref()
            {
                if let Ok(Some((path, mime, ext))) = ensure_cached_image(cfg, url, images_dir) {
                    let hash = sha1_hex(url);
                    let resource_path = format!("images/{}{}", hash, ext);
                    if !resources_added.contains(&resource_path)
                        && let Ok(bytes) = fs::read(&path)
                        && epub.add_resource_bytes(&resource_path, bytes, mime).is_ok()
                    {
                        resources_added.insert(resource_path.clone());
                    }
                    if resources_added.contains(&resource_path) {
                        avatar_html = format!(
                            "<img class=\"avatar\" alt=\"\" src=\"{}\"/>",
                            escape_html(&resource_path)
                        );
                        *avatar_used += 1;
                    } else {
                        debug!(target: "segment", url = %url, "avatar not added to epub resources (read/add_resource failed)");
                    }
                } else {
                    debug!(target: "segment", url = %url, "avatar ensure_cached_image failed/empty");
                }
            }

            let mut images_html = String::new();
            if cfg.download_comment_images {
                let mut imgs = Vec::new();
                for img in &item.images {
                    let url = img.url.trim();
                    if url.is_empty() {
                        continue;
                    }
                    if let Ok(Some((path, mime, ext))) = ensure_cached_image(cfg, url, images_dir) {
                        let hash = sha1_hex(url);
                        let resource_path = format!("images/{}{}", hash, ext);
                        if !resources_added.contains(&resource_path)
                            && let Ok(bytes) = fs::read(&path)
                            && epub.add_resource_bytes(&resource_path, bytes, mime).is_ok()
                        {
                            resources_added.insert(resource_path.clone());
                        }
                        if resources_added.contains(&resource_path) {
                            imgs.push(format!(
                                "<img alt=\"\" src=\"{}\"/>",
                                escape_html(&resource_path)
                            ));
                            *image_used += 1;
                        } else {
                            debug!(target: "segment", url = %url, "comment image not added to epub resources (read/add_resource failed)");
                        }
                    } else {
                        debug!(target: "segment", url = %url, "comment image ensure_cached_image failed/empty");
                    }
                }
                if !imgs.is_empty() {
                    images_html = format!("<div class=\"seg-images\">{}</div>", imgs.join(""));
                }
            }

            let mut meta_line = String::new();
            meta_line.push_str("<small class=\"seg-meta\">");
            meta_line.push_str(&avatar_html);
            meta_line.push_str(&format!("作者：{}", escape_comment_text(user)));

            if let Some(timestamp) = item
                .created_ts
                .and_then(|ts| render_comment_timestamp(ts, popup))
            {
                meta_line.push_str(&format!(" | 时间：{timestamp}"));
            }
            meta_line.push_str(&format!(" | 赞：{}", item.digg_count));
            meta_line.push_str("</small>");

            html.push_str("<li class=\"seg-item\">");
            html.push_str(&format!("<p>{}</p>", text));
            if !images_html.is_empty() {
                html.push_str(&images_html);
            }
            html.push_str(&format!("<p>{}</p>", meta_line));
            html.push_str("</li>");
        }
        html
    }
}

#[cfg(feature = "official-api")]
fn escape_comment_text(text: &str) -> String {
    let mut escaped = escape_html(text);
    escaped.retain(|ch| {
        !matches!(ch, '\x00'..='\x08' | '\x0b'..='\x0c' | '\x0e'..='\x1f' | '\u{fffe}' | '\u{ffff}')
    });
    escaped
}

#[cfg(feature = "official-api")]
fn render_comment_timestamp(mut timestamp: i64, popup: bool) -> Option<String> {
    if timestamp > 1_000_000_000_000 {
        timestamp /= 1000;
    }
    if timestamp <= 0 {
        return None;
    }
    if popup
        && let Ok(date_time) = OffsetDateTime::from_unix_timestamp(timestamp)
        && let Some(local) = date_time.checked_to_offset(offset!(+8))
    {
        return Some(local.date().to_string());
    }
    Some(timestamp.to_string())
}
