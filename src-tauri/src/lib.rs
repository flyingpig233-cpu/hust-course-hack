//! Tauri shell around the `hust-course-hack` crawler core.

mod ai_config;
mod commands;
mod events;
mod login;
mod session;
mod state;
mod ulearning;
mod zhihuishu;
mod zhs_exam;

use state::AppState;

pub fn run() {
    #[cfg(debug_assertions)]
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(AppState::default())
        .setup(|app| {
            login::cleanup_stale_login_dirs();
            // Re-establish a remembered login while the UI starts up.
            tauri::async_runtime::spawn(session::restore(app.handle().clone()));
            #[cfg(debug_assertions)]
            login::debug_open_login_from_env(app.handle());
            #[cfg(debug_assertions)]
            zhs_exam::debug_open_exam_from_env(app.handle());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::open_login_window,
            commands::restore_status,
            commands::session_info,
            commands::disconnect,
            commands::list_courses,
            commands::fetch_course,
            commands::watch_course,
            commands::complete_documents,
            commands::complete_quizzes,
            commands::answer_bank_info,
            commands::cancel_job,
            commands::save_text_file,
            ai_config::ai_answer_config_get,
            ai_config::ai_answer_config_set,
            ai_config::ai_answer_config_clear,
            zhihuishu::zhs_list_courses,
            zhihuishu::zhs_add_course,
            zhihuishu::zhs_course_detail,
            zhihuishu::zhs_watch_videos,
            zhihuishu::zhs_meet_list,
            zhihuishu::zhs_meet_progress,
            zhihuishu::zhs_meet_watch,
            zhihuishu::zhs_exception_status,
            zhihuishu::zhs_cancel_job,
            ulearning::ul_list_courses,
            ulearning::ul_course_detail,
            ulearning::ul_check,
            ulearning::ul_watch,
            ulearning::ul_cancel_job,
            zhs_exam::zhs_exam_list,
            zhs_exam::zhs_exam_paper,
            zhs_exam::zhs_exam_plan,
            zhs_exam::zhs_exam_answer,
            zhs_exam::zhs_exam_bank_info,
            zhs_exam::zhs_exam_record_ai,
            zhs_exam::zhs_exam_open_check_window,
            zhs_exam::zhs_exam_open_attempt_window,
            zhs_exam::zhs_exam_webview_plan,
            zhs_exam::zhs_exam_webview_submitted,
            zhs_exam::zhs_exam_js_error,
            zhs_exam::zhs_exam_summary,
            zhs_exam::zhs_exam_redo,
            zhs_exam::zhs_exam_redo_result,
            zhs_exam::zhs_exam_solve_captcha,
            zhs_exam::zhs_exam_open_exam_login,
        ])
        .run(tauri::generate_context!())
        .expect("error while running HUST Course Hack");
}
