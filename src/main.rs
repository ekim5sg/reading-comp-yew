use gloo::timers::callback::Timeout;
use gloo_net::http::Request;
use js_sys::Date;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::spawn_local;
use web_sys::{
    window, CanvasRenderingContext2d, HtmlCanvasElement, HtmlInputElement, HtmlSelectElement,
    SpeechSynthesisUtterance, Storage,
};
use yew::prelude::*;
use urlencoding::encode; // ✅ for data: URL

// ======= Config =======
const WORKER_URL: &str = "https://reading-comp-worker.mikegyver.workers.dev";

// ======= Data types =======

#[derive(Deserialize, Debug, Clone)]
struct StoryPack {
    story_title: String,
    paragraphs: Vec<String>,
    questions: Vec<Question>,
}

#[derive(Deserialize, Debug, Clone)]
struct Question {
    prompt: String,
    choices: Vec<String>,
    answer_index: usize,
    cite_paragraph: usize, // 1-based index
}

#[derive(Serialize)]
struct GeneratePayload {
    grade: u8,
    paragraph_count: u8,
    question_count: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    topic: Option<String>,
}

#[derive(Clone, PartialEq)]
struct AnswerState {
    selected: Option<usize>,
    correct: Option<bool>,
}

#[derive(Serialize, Deserialize, Clone)]
struct ScoreEntry {
    ts_iso: String,
    correct: usize,
    total: usize,
    percent: f64,
}

const LS_KEY: &str = "readingComp.scores.v1";

// ======= localStorage helpers =======

fn get_storage() -> Option<Storage> {
    window()?.local_storage().ok().flatten()
}

fn push_score_history(entry: &ScoreEntry) {
    if let Some(ls) = get_storage() {
        let mut arr: Vec<ScoreEntry> = ls
            .get_item(LS_KEY)
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        arr.push(entry.clone());
        if arr.len() > 30 {
            let start = arr.len() - 30;
            arr = arr[start..].to_vec();
        }
        let _ = ls.set_item(LS_KEY, &serde_json::to_string(&arr).unwrap());
    }
}

fn read_score_history() -> Vec<ScoreEntry> {
    if let Some(ls) = get_storage() {
        if let Ok(Some(s)) = ls.get_item(LS_KEY) {
            if let Ok(v) = serde_json::from_str::<Vec<ScoreEntry>>(&s) {
                return v;
            }
        }
    }
    vec![]
}

// ======= tiny bar chart =======

#[allow(deprecated)]
fn draw_chart(canvas_id: &str, data: &[ScoreEntry]) {
    let Some(win) = window() else { return; };
    let Some(doc) = win.document() else { return; };
    let Some(el) = doc.get_element_by_id(canvas_id) else { return; };
    let Ok(canvas) = el.dyn_into::<HtmlCanvasElement>() else { return; };

    let Ok(Some(ctx_any)) = canvas.get_context("2d") else { return; };
    let Ok(ctx) = ctx_any.dyn_into::<CanvasRenderingContext2d>() else { return; };

    // background
    ctx.set_fill_style(&JsValue::from_str("#0c1526"));
    let _ = ctx.fill_rect(0.0, 0.0, canvas.width() as f64, canvas.height() as f64);

    if data.is_empty() {
        return;
    }

    let w = canvas.width() as f64;
    let h = canvas.height() as f64;
    let n = data.len() as f64;
    let bar_w = (w / n).max(6.0);
    let gap = 2.0;

    for (i, s) in data.iter().enumerate() {
        let pct = s.percent.clamp(0.0, 100.0);
        let bh = (pct / 100.0) * (h - 10.0);
        let x = i as f64 * bar_w;
        let y = h - bh;

        // bar
        ctx.set_fill_style(&JsValue::from_str("#79c0ff"));
        let _ = ctx.fill_rect(x + gap, y, bar_w - gap * 2.0, bh);

        // faint 100% line
        ctx.set_fill_style(&JsValue::from_str("#1f2b44"));
        let _ = ctx.fill_rect(0.0, 5.0, w, 1.0);
    }
}

// ======= util =======

fn scroll_to_paragraph(idx1: usize) {
    if let Some(win) = window() {
        if let Some(doc) = win.document() {
            let id = format!("para-{}", idx1);
            if let Some(el) = doc.get_element_by_id(&id) {
                el.scroll_into_view_with_bool(true);
                // quick ring highlight
                let _ = el.set_attribute(
                    "style",
                    "transition: box-shadow .3s ease; box-shadow: 0 0 0 4px #79c0ff; border-radius:12px;",
                );
                let el_clone = el.clone();
                Timeout::new(600, move || {
                    let _ = el_clone.set_attribute("style", "");
                })
                .forget();
            }
        }
    }
}

// ======= App =======

#[function_component(App)]
fn app() -> Html {
    let grade = use_state(|| 2u8);
    let paragraph_count = use_state(|| 8u8);
    let question_count = use_state(|| 8u8);
    let topic = use_state(|| String::new());
    let loading = use_state(|| false);
    let error = use_state(|| None as Option<String>);
    let story = use_state(|| None as Option<StoryPack>);
    let answers = use_state(|| Vec::<AnswerState>::new());
    let score = use_state(|| None as Option<(usize, usize)>);
    let show_evidence = use_state(|| true);
    let chart_refresh = use_state(|| 0u32);

    // UX nudges / prompts
    let nudge_score_btn = use_state(|| false);
    let nudge_export_btn = use_state(|| false);
    let show_score_prompt = use_state(|| false);

    // ======= Read Aloud controls =======
    let speak = {
        let story = story.clone();
        Callback::from(move |_| {
            if let Some(win) = window() {
                if let Ok(synth) = win.speech_synthesis() {
                    let _ = synth.cancel();
                    if let Some(s) = story.as_ref() {
                        let text = format!("{}.\n{}", s.story_title, s.paragraphs.join(" "));
                        let utt = SpeechSynthesisUtterance::new_with_text(&text).unwrap();
                        utt.set_rate(0.95);
                        let _ = synth.speak(&utt);
                    }
                }
            }
        })
    };
    let pause_speech = Callback::from(move |_| {
        if let Some(win) = window() {
            if let Ok(synth) = win.speech_synthesis() {
                let _ = synth.pause();
            }
        }
    });
    let resume_speech = Callback::from(move |_| {
        if let Some(win) = window() {
            if let Ok(synth) = win.speech_synthesis() {
                let _ = synth.resume();
            }
        }
    });
    let stop_speech = Callback::from(move |_| {
        if let Some(win) = window() {
            if let Ok(synth) = win.speech_synthesis() {
                let _ = synth.cancel();
            }
        }
    });

    // ======= Generate story/questions =======
    let generate = {
        let grade_h = grade.clone();
        let paragraph_count_h = paragraph_count.clone();
        let question_count_h = question_count.clone();
        let topic_h = topic.clone();
        let loading_h = loading.clone();
        let error_h = error.clone();
        let story_h = story.clone();
        let answers_h = answers.clone();
        let score_h = score.clone();
        let nudge_score_btn_h = nudge_score_btn.clone();
        let nudge_export_btn_h = nudge_export_btn.clone();
        let show_score_prompt_h = show_score_prompt.clone();

        Callback::from(move |_| {
            let grade = *grade_h;
            let paragraph_count = *paragraph_count_h;
            let question_count = *question_count_h;
            let topic_val = (*topic_h).clone();

            let loading = loading_h.clone();
            let error = error_h.clone();
            let story = story_h.clone();
            let answers = answers_h.clone();
            let score = score_h.clone();
            let nudge_score_btn = nudge_score_btn_h.clone();
            let nudge_export_btn = nudge_export_btn_h.clone();
            let show_score_prompt = show_score_prompt_h.clone();

            // reset nudges/prompts on new generation
            nudge_score_btn.set(false);
            nudge_export_btn.set(false);
            show_score_prompt.set(false);

            let trimmed = topic_val.trim().to_string();
            let payload = GeneratePayload {
                grade,
                paragraph_count,
                question_count,
                topic: if trimmed.is_empty() { None } else { Some(trimmed) },
            };

            loading.set(true);
            error.set(None);
            score.set(None);

            let base = WORKER_URL.trim_end_matches('/').to_string();

            spawn_local(async move {
                let res = Request::post(&format!("{}/api/generate", base))
                    .header("Content-Type", "application/json")
                    .body(serde_json::to_string(&payload).unwrap())
                    .unwrap()
                    .send()
                    .await;

                match res {
                    Ok(resp) if resp.status() == 200 => match resp.json::<StoryPack>().await {
                        Ok(pack) => {
                            answers.set(vec![
                                AnswerState {
                                    selected: None,
                                    correct: None
                                };
                                pack.questions.len()
                            ]);
                            story.set(Some(pack));
                        }
                        Err(e) => error.set(Some(format!("Parse error: {}", e))),
                    },
                    Ok(resp) => {
                        let text = resp.text().await.unwrap_or_default();
                        error.set(Some(format!("Server error {}: {}", resp.status(), text)));
                    }
                    Err(e) => error.set(Some(format!("Network error: {}", e))),
                }
                loading.set(false);
            });
        })
    };

    // ======= Select answers (with nudge/prompt when all selected) =======
    let on_select = {
        let answers = answers.clone();
        let story = story.clone();
        let nudge_score_btn = nudge_score_btn.clone();
        let show_score_prompt_h = show_score_prompt.clone();

        Callback::from(move |(idx, choice): (usize, usize)| {
            let mut a = (*answers).clone();
            if let Some(pack) = story.as_ref() {
                let correct = pack.questions[idx].answer_index == choice;
                a[idx] = AnswerState {
                    selected: Some(choice),
                    correct: Some(correct),
                };
                answers.set(a.clone());

                let all_selected = a.iter().all(|ans| ans.selected.is_some());
                if all_selected && !a.is_empty() {
                    nudge_score_btn.set(true);
                    show_score_prompt_h.set(true);

                    if let Some(doc) = window().and_then(|w| w.document()) {
                        if let Some(el) = doc.get_element_by_id("scoreBtn") {
                            let _ = el.dyn_into::<web_sys::HtmlElement>().map(|e| e.focus());
                        }
                    }
                    {
                        let show_score_prompt_h2 = show_score_prompt_h.clone();
                        Timeout::new(4000, move || show_score_prompt_h2.set(false)).forget();
                    }
                }
            }
        })
    };

    // ======= Score =======
    let on_score = {
        let answers = answers.clone();
        let score = score.clone();
        let chart_refresh = chart_refresh.clone();
        let nudge_score_btn = nudge_score_btn.clone();
        let nudge_export_btn = nudge_export_btn.clone();

        Callback::from(move |_| {
            let total = answers.len();
            let mut right = 0usize;
            for a in answers.iter() {
                if matches!(a.correct, Some(true)) {
                    right += 1;
                }
            }
            let percent = if total > 0 {
                (right as f64) / (total as f64) * 100.0
            } else {
                0.0
            };
            score.set(Some((right, total)));

            let now: String = Date::new_0().to_iso_string().into();
            push_score_history(&ScoreEntry {
                ts_iso: now,
                correct: right,
                total,
                percent,
            });
            chart_refresh.set((*chart_refresh) + 1);

            nudge_score_btn.set(false);
            nudge_export_btn.set(true);

            if let Some(doc) = window().and_then(|w| w.document()) {
                if let Some(el) = doc.get_element_by_id("exportBtn") {
                    let _ = el.dyn_into::<web_sys::HtmlElement>().map(|e| e.focus());
                }
            }
        })
    };

    // reset answers
    let reset_answers = {
        let answers = answers.clone();
        let score = score.clone();
        let nudge_score_btn = nudge_score_btn.clone();
        let nudge_export_btn = nudge_export_btn.clone();
        let show_score_prompt_h = show_score_prompt.clone();
        Callback::from(move |_| {
            let n = answers.len();
            answers.set(vec![
                AnswerState {
                    selected: None,
                    correct: None
                };
                n
            ]);
            score.set(None);
            nudge_score_btn.set(false);
            nudge_export_btn.set(false);
            show_score_prompt_h.set(false);
        })
    };

    // draw chart whenever chart_refresh changes
    {
        let chart_refresh = chart_refresh.clone();
        use_effect_with(chart_refresh.clone(), move |_| {
            draw_chart("scoreChart", &read_score_history());
            || ()
        });
    }

    // evidence set after scoring (missed questions only)
    let evidence_set: HashSet<usize> = {
        let mut hs = HashSet::new();
        if *show_evidence {
            if let (Some(pack), Some((_r, _t))) = (story.as_ref(), score.as_ref()) {
                for (i, q) in pack.questions.iter().enumerate() {
                    if let Some(ans) = answers.get(i) {
                        if matches!(ans.correct, Some(false)) {
                            hs.insert(q.cite_paragraph);
                        }
                    }
                }
            }
        }
        hs
    };

    // ======= Export results (new tab with working Download) =======
    let export_pdf = {
        let story = story.clone();
        let answers = answers.clone();
        let score = score.clone();
        let nudge_export_btn = nudge_export_btn.clone();

        Callback::from(move |_| {
            if let Some(win) = web_sys::window() {
                // Build the report body
                let mut report = String::new();
                if let Some(pack) = story.as_ref() {
                    if let Some((right, total)) = *score {
                        report.push_str(&format!(
                            "<p><b>Score:</b> {}/{} ({:.0}%)</p>",
                            right, total, (right as f64 / total as f64) * 100.0
                        ));
                    }
                    report.push_str("<h1 style='font-family:system-ui;margin:0 0 6px'>Reading Comprehension Report</h1>");
                    report.push_str(&format!("<h2 style='font-family:system-ui;margin:0 0 12px'>{}</h2>", pack.story_title));
                    for (i, p) in pack.paragraphs.iter().enumerate() {
                        report.push_str(&format!("<p><b>Para {}</b> — {}</p>", i + 1, p));
                    }
                    report.push_str("<hr><h2 style='font-family:system-ui;margin:10px 0'>Questions</h2>");
                    for (i, q) in pack.questions.iter().enumerate() {
                        let a = answers
                            .get(i)
                            .cloned()
                            .unwrap_or(AnswerState { selected: None, correct: None });
                        let sel = a.selected.unwrap_or(usize::MAX);
                        report.push_str(&format!(
                            "<div style='margin:8px 0'><b>Q{}:</b> {} <span style='color:#666'>(see Para {})</span><ol>",
                            i + 1, q.prompt, q.cite_paragraph
                        ));
                        for (ci, c) in q.choices.iter().enumerate() {
                            let mark = if ci == q.answer_index {
                                " (correct)"
                            } else if ci == sel {
                                " (your choice)"
                            } else { "" };
                            report.push_str(&format!("<li>{}{}</li>", c, mark));
                        }
                        let correct = matches!(a.correct, Some(true));
                        report.push_str(&format!(
                            "</ol><div>Result: <b style='color:{}'>{}</b></div></div>",
                            if correct { "#1a9f5d" } else { "#c75656" },
                            if correct { "Correct" } else { "Missed" }
                        ));
                    }
                } else {
                    report.push_str("<p>No results.</p>");
                }

                // 1) A minimal, self-contained HTML to be *downloaded* (no toolbar)
                let download_html = format!(
                    "<!doctype html><html><head><meta charset='utf-8'>
                     <title>Reading Report</title>
                     <meta name='viewport' content='width=device-width,initial-scale=1'>
                     <style>
                       body {{ font-family: system-ui, Segoe UI, Roboto, Arial; margin: 20px; color: #111; }}
                       h1,h2 {{ margin: 0 0 8px; }}
                       p,li,div {{ font-size: 14px; line-height: 1.45; }}
                     </style>
                     </head><body>{}</body></html>",
                    report
                );
                let data_url = format!(
                    "data:text/html;charset=utf-8,{}",
                    encode(&download_html)
                );

                // 2) The printable page opened in a new tab, with Print + a *real* anchor download
                let ts_raw: String = Date::new_0().to_iso_string().into();
                let filename = format!("reading_report_{}.html", ts_raw.replace(':', "-").replace('.', "-"));

                let printable = format!(
                    "<!doctype html><html><head><meta charset='utf-8'>
                     <title>Reading Report</title>
                     <meta name='viewport' content='width=device-width,initial-scale=1'>
                     <style>
                       :root {{ --ink:#111; --muted:#666; }}
                       body {{ font-family: system-ui, Segoe UI, Roboto, Arial; margin: 20px; color: var(--ink); }}
                       h1,h2 {{ margin: 0 0 8px; }}
                       p,li,div {{ font-size: 14px; line-height: 1.45; }}
                       .bar {{ display:flex; gap:10px; align-items:center; margin-bottom:14px; flex-wrap:wrap; }}
                       .btn {{ border:1px solid #ccc; border-radius:8px; padding:8px 12px; cursor:pointer; background:#f6f7fb; text-decoration:none; color:#111; }}
                       .muted {{ color: var(--muted); font-size: 13px; }}
                       @media print {{ .bar {{ display:none }} }}
                     </style>
                     </head>
                     <body>
                       <div class='bar'>
                         <button class='btn' onclick='window.print()'>🖨️ Print PDF</button>
                         <a class='btn' href='{data_url}' download='{filename}'>⬇️ Download .html</a>
                         <span class='muted'>Tip: choose “Save as PDF” after Print.</span>
                       </div>
                       {report}
                     </body></html>"
                );

                // Open printable page in a new tab
                if let Ok(Some(new_win)) = win.open_with_url_and_target("about:blank", "_blank") {
                    if let Some(doc2) = new_win.document() {
                        if let Some(body) = doc2.body() {
                            body.set_inner_html(&printable);
                        } else if let Some(el) = doc2.document_element() {
                            el.set_inner_html(&printable);
                        }
                    }
                }

                // turn off export nudge after use
                nudge_export_btn.set(false);
            }
        })
    };

    // ======= Story + Questions UI blocks =======

    let story_block = {
        let story = story.clone();
        let answers = answers.clone();
        let on_select = on_select.clone();
        let score = score.clone();
        let show_evidence_now = *show_evidence;
        let nudge_score_btn_now = *nudge_score_btn;
        let nudge_export_btn_now = *nudge_export_btn;
        let show_score_prompt_now = *show_score_prompt;

        let glow_style = "box-shadow:0 0 0 3px #79c0ff, 0 0 14px #79c0ff; transform:scale(1.02);";

        html! {
            <>
            {
                story.as_ref().map(|pack| html!{
                    <>
                      <div class="card story" id="story">
                        <h2>{ &pack.story_title }</h2>
                        {
                          for pack.paragraphs.iter().enumerate().map(|(i,p)| {
                              let idx1 = i + 1;
                              let mut class = String::new();
                              if show_evidence_now && evidence_set.contains(&idx1) {
                                  class.push_str("evidence");
                              }
                              html!{
                                <p id={format!("para-{}", idx1)} class={class}>
                                  <span class="pill">{ format!("Para {}", idx1) }</span>{ p }
                                </p>
                              }
                          })
                        }
                        <div class="tiny">{ "Tip: click “🔊 Read Aloud” to hear the story." }</div>
                      </div>

                      <div class="card">
                        <h2>{ "Questions" }</h2>
                        {
                          for pack.questions.iter().enumerate().map(|(i,q)| {
                              let a = answers.get(i).cloned().unwrap_or(AnswerState{selected:None, correct:None});
                              html!{
                                <div class="q card" style="margin:12px 0;">
                                  <div><strong>{ format!("Q{}: {}", i+1, q.prompt) }</strong></div>
                                  <div class="tiny">
                                    { format!("(Check paragraph {})", q.cite_paragraph) }
                                    { " · " }
                                    <button class="link" onclick={{
                                      let cp = q.cite_paragraph;
                                      Callback::from(move |_| scroll_to_paragraph(cp))
                                    }}>{ "Jump to paragraph" }</button>
                                  </div>
                                  <div class="choices">
                                    {
                                      for q.choices.iter().enumerate().map(|(ci,choice)| {
                                        let checked = matches!(a.selected, Some(x) if x==ci);
                                        let class = if let Some(true) = a.correct {
                                          if checked { "choice correct" } else { "choice" }
                                        } else if let Some(false) = a.correct {
                                          if checked { "choice incorrect" } else { "choice" }
                                        } else { "choice" };
                                        let on_change = {
                                            let on_select = on_select.clone();
                                            Callback::from(move |_| on_select.emit((i, ci)))
                                        };
                                        html!{
                                          <label class={class}>
                                            <input type="radio" name={format!("q{}", i)} checked={checked} onchange={on_change} />
                                            { choice }
                                          </label>
                                        }
                                      })
                                    }
                                  </div>
                                </div>
                              }
                          })
                        }

                        <div class="toolbar" style="margin-top:10px; gap:10px; flex-wrap:wrap;">
                          <button
                            id="scoreBtn"
                            style={ if nudge_score_btn_now { glow_style } else { "" } }
                            onclick={on_score.clone()}
                          >
                            { "Score My Answers" }
                          </button>

                          <button class="link" onclick={reset_answers}>{ "Clear Answers" }</button>

                          <label style="display:flex; align-items:center; gap:8px;">
                            <input id="evidenceToggle" type="checkbox" checked={*show_evidence}
                              onchange={{
                                let show_evidence = show_evidence.clone();
                                Callback::from(move |e: Event| {
                                  let v = e.target_unchecked_into::<HtmlInputElement>().checked();
                                  show_evidence.set(v);
                                })
                              }} />
                            { "Show evidence (highlight cited paragraphs for missed questions)" }
                          </label>

                          <button
                            id="exportBtn"
                            style={ if nudge_export_btn_now { glow_style } else { "" } }
                            onclick={export_pdf.clone()}
                            title="Open report in a new tab"
                          >
                            { "Export results" }
                          </button>

                          <span style="display:inline-flex; gap:6px; align-items:center;">
                            <button onclick={speak.clone()}>{ "🔊 Read Aloud" }</button>
                            <button onclick={pause_speech.clone()} class="link">{ "⏸️ Pause" }</button>
                            <button onclick={resume_speech.clone()} class="link">{ "▶️ Resume" }</button>
                            <button onclick={stop_speech.clone()} class="link">{ "⏹️ Stop" }</button>
                          </span>
                        </div>

                        {
                          score.as_ref().map(|(right,total)| html!{
                            <p class="score">{ format!("Score: {}/{} ({:.0}%)", right, total, (*right as f64)/(*total as f64)*100.0) }</p>
                          })
                        }
                      </div>

                      // Lightweight popup cue when all questions are selected
                      {
                        if show_score_prompt_now {
                            html!{
                              <div
                                onclick={{
                                  let show_score_prompt_h = show_score_prompt.clone();
                                  Callback::from(move |_| show_score_prompt_h.set(false))
                                }}
                                style="
                                  position:fixed; inset:0;
                                  background:rgba(0,0,0,.35);
                                  display:flex; align-items:center; justify-content:center;
                                  z-index:9999;
                                "
                              >
                                <div style="
                                  background:#111a2a; color:#e7f0ff;
                                  border:1px solid #2b3c5e; border-radius:16px;
                                  padding:16px 18px; max-width:460px; text-align:center;
                                  box-shadow:0 6px 24px rgba(0,0,0,.45);
                                ">
                                  <h3 style="margin:0 0 8px; color:#79c0ff;">{"All set!"}</h3>
                                  <p style="margin:0 0 12px;">{"You answered every question. Tap “Score My Answers” to see your results."}</p>
                                  <button
                                    onclick={{
                                        let show_score_prompt_h = show_score_prompt.clone();
                                        Callback::from(move |_| show_score_prompt_h.set(false))
                                    }}
                                    style="margin-top:6px;"
                                  >{ "Got it" }</button>
                                </div>
                              </div>
                            }
                        } else { html!{} }
                      }

                      <div class="card">
                        <h2>{ "Progress" }</h2>
                        <div class="chart-wrap">
                          <canvas id="scoreChart" width="320" height="120"></canvas>
                          <div class="tiny">
                            { "Bars show your last scores. Aim for 100%! " }
                            <button class="link" onclick={{
                              Callback::from(move |_| {
                                if let Some(ls) = get_storage() {
                                  let _ = ls.remove_item(LS_KEY);
                                }
                                draw_chart("scoreChart", &read_score_history());
                              })
                            }}>{ "Clear history" }</button>
                          </div>
                        </div>
                      </div>
                    </>
                })
            }
            </>
        }
    };

    // ======= Shell & controls =======

    html! {
      <>
        <div class="card">
          <div class="row">
            <div>
              <label>{ "Grade" }</label>
              <select value={grade.to_string()} onchange={{
                let grade = grade.clone();
                move |e: Event| {
                  let v = e.target_unchecked_into::<HtmlSelectElement>().value();
                  grade.set(v.parse().unwrap_or(2));
                }
              }}>
                <option value="2">{ "2" }</option>
                <option value="3">{ "3" }</option>
              </select>
            </div>

            <div>
              <label>{ "Paragraphs (6–10)" }</label>
              <input type="number" min="6" max="10" value={paragraph_count.to_string()} oninput={{
                let paragraph_count = paragraph_count.clone();
                move |e: InputEvent| {
                  let v = e.target_unchecked_into::<HtmlInputElement>().value();
                  let n: u8 = v.parse().unwrap_or(8);
                  paragraph_count.set(n.clamp(6,10));
                }
              }} />
            </div>

            <div>
              <label>{ "Questions (6–10)" }</label>
              <input type="number" min="6" max="10" value={question_count.to_string()} oninput={{
                let question_count = question_count.clone();
                move |e: InputEvent| {
                  let v = e.target_unchecked_into::<HtmlInputElement>().value();
                  let n: u8 = v.parse().unwrap_or(8);
                  question_count.set(n.clamp(6,10));
                }
              }} />
            </div>
          </div>

          <div class="row" style="margin-top:8px;">
            <div>
              <label>{ "Optional Topic (e.g., 'friendly robots', 'national parks')" }</label>
              <input value={(*topic).clone()} oninput={{
                let topic = topic.clone();
                move |e: InputEvent| {
                  topic.set(e.target_unchecked_into::<HtmlInputElement>().value());
                }
              }} />
            </div>
          </div>

          <div class="toolbar" style="margin-top:12px;">
            <button onclick={generate.clone()} disabled={*loading}>
              { if *loading { "Making your story…" } else { "Generate Story + Questions" } }
            </button>
            <button onclick={speak.clone()}>{ "🔊 Read Aloud" }</button>
            <button onclick={pause_speech.clone()} class="link">{ "⏸️ Pause" }</button>
            <button onclick={resume_speech.clone()} class="link">{ "▶️ Resume" }</button>
            <button onclick={stop_speech.clone()} class="link">{ "⏹️ Stop" }</button>
          </div>

          { error.as_ref().map(|e| html!{ <p style="color:#ff8585; margin-top:8px;">{ e }</p> }) }
        </div>

        { story_block }
      </>
    }
}

// Mount into #root so the rest of your DOM stays visible
fn main() {
    let window = web_sys::window().expect("no window");
    let document = window.document().expect("no document");
    let root = document
        .get_element_by_id("root")
        .expect("missing #root in index.html");

    yew::Renderer::<App>::with_root(root).render();
}