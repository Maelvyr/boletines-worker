use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Multipart, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::json;
use std::{
    path::PathBuf,
    process::Command,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::Semaphore;

const MAX_FILE_BYTES: usize = 15 * 1024 * 1024;
const CONVERT_TIMEOUT_SECS: u64 = 120;
const INSPECT_TIMEOUT_SECS: u64 = 60;
const INSPECT_CONCURRENCY: usize = 2;

#[derive(Clone)]
struct AppState {
    token: Arc<String>,
    semaphore: Arc<Semaphore>,
    inspect_semaphore: Arc<Semaphore>,
}

#[derive(Debug)]
enum InspectError {
    /// El PDF no se pudo procesar (formato inválido, proceso fallido o timeout).
    Process(String),
    /// Fallo interno del worker (temporales, spawn, etc.).
    Internal(String),
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

fn authorized(headers: &HeaderMap, expected: &str) -> bool {
    headers
        .get("x-worker-token")
        .and_then(|v| v.to_str().ok())
        .map(|v| v == expected)
        .unwrap_or(false)
}

fn convert_in_background(docx: Vec<u8>) -> Result<Vec<u8>, String> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_nanos();
    let base: PathBuf = std::env::temp_dir().join(format!("boletines-worker-{nanos}"));
    let profile = base.join("profile");
    std::fs::create_dir_all(&profile).map_err(|e| e.to_string())?;
    let input = base.join("input.docx");
    std::fs::write(&input, docx).map_err(|e| e.to_string())?;

    let output = Command::new("timeout")
        .arg(CONVERT_TIMEOUT_SECS.to_string())
        .arg("soffice")
        .arg(format!(
            "-env:UserInstallation=file://{}",
            profile.display()
        ))
        .args([
            "--headless",
            "--norestore",
            "--convert-to",
            "pdf",
            "--outdir",
        ])
        .arg(&base)
        .arg(&input)
        .output()
        .map_err(|e| format!("No se pudo ejecutar LibreOffice: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let _ = std::fs::remove_dir_all(&base);
        return Err(format!(
            "LibreOffice falló ({}): {} {}",
            output.status,
            stderr.trim(),
            stdout.trim()
        ));
    }

    let pdf_path = base.join("input.pdf");
    let pdf = std::fs::read(&pdf_path).map_err(|e| format!("LibreOffice no generó el PDF: {e}"));
    let _ = std::fs::remove_dir_all(&base);
    pdf
}

fn inspect_pdf_in_background(pdf: Vec<u8>) -> Result<String, InspectError> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| InspectError::Internal(e.to_string()))?
        .as_nanos();
    let base: PathBuf = std::env::temp_dir().join(format!("boletines-worker-inspect-{nanos}"));
    std::fs::create_dir_all(&base).map_err(|e| InspectError::Internal(e.to_string()))?;

    let result = (|| {
        let input = base.join("input.pdf");
        let output = base.join("output.txt");
        std::fs::write(&input, &pdf).map_err(|e| {
            InspectError::Internal(format!("No se pudo escribir el PDF temporal: {e}"))
        })?;

        let process = Command::new("timeout")
            .arg(INSPECT_TIMEOUT_SECS.to_string())
            .arg("pdftotext")
            .args(["-layout", "-enc", "UTF-8"])
            .arg(&input)
            .arg(&output)
            .output()
            .map_err(|e| InspectError::Internal(format!("No se pudo ejecutar pdftotext: {e}")))?;

        if !process.status.success() {
            let stderr = String::from_utf8_lossy(&process.stderr);
            return Err(InspectError::Process(format!(
                "pdftotext falló ({}): {}",
                process.status,
                stderr.trim()
            )));
        }

        let text = std::fs::read(&output)
            .map_err(|e| InspectError::Internal(format!("pdftotext no generó la salida: {e}")))?;
        let text = String::from_utf8_lossy(&text);
        if text.chars().all(char::is_whitespace) {
            Ok(String::new())
        } else {
            Ok(text.into_owned())
        }
    })();

    let _ = std::fs::remove_dir_all(&base);
    result
}

async fn health() -> impl IntoResponse {
    Json(json!({ "ok": true, "service": "boletines-worker" }))
}

async fn convert(
    State(state): State<AppState>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Response {
    if !authorized(&headers, &state.token) {
        return error(StatusCode::UNAUTHORIZED, "Token inválido.");
    }

    let mut file_bytes: Option<Vec<u8>> = None;
    loop {
        match multipart.next_field().await {
            Ok(Some(field)) => {
                if field.name() == Some("file") {
                    let file_name = field.file_name().unwrap_or("input.docx").to_string();
                    if !file_name.to_lowercase().ends_with(".docx") {
                        return error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "Solo se acepta DOCX.");
                    }
                    match field.bytes().await {
                        Ok(bytes) => {
                            if bytes.len() > MAX_FILE_BYTES {
                                return error(
                                    StatusCode::PAYLOAD_TOO_LARGE,
                                    "Archivo demasiado grande.",
                                );
                            }
                            file_bytes = Some(bytes.to_vec());
                        }
                        Err(_) => {
                            return error(StatusCode::BAD_REQUEST, "No se pudo leer el archivo.");
                        }
                    }
                }
            }
            Ok(None) => break,
            Err(_) => return error(StatusCode::BAD_REQUEST, "Multipart inválido."),
        }
    }

    let Some(docx) = file_bytes else {
        return error(StatusCode::BAD_REQUEST, "Falta el campo file.");
    };

    let permit = match state.semaphore.acquire().await {
        Ok(p) => p,
        Err(_) => return error(StatusCode::SERVICE_UNAVAILABLE, "Worker ocupado."),
    };
    let result = tokio::task::spawn_blocking(move || convert_in_background(docx)).await;
    drop(permit);

    match result {
        Ok(Ok(pdf)) => {
            let mut response = Response::new(Bytes::from(pdf).into());
            response.headers_mut().insert(
                axum::http::header::CONTENT_TYPE,
                axum::http::HeaderValue::from_static("application/pdf"),
            );
            response
        }
        Ok(Err(message)) => error(StatusCode::INTERNAL_SERVER_ERROR, &message),
        Err(e) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("Worker error: {e}"),
        ),
    }
}

async fn inspect(
    State(state): State<AppState>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Response {
    if !authorized(&headers, &state.token) {
        return error(StatusCode::UNAUTHORIZED, "Token inválido.");
    }

    let mut file_bytes: Option<Vec<u8>> = None;
    loop {
        match multipart.next_field().await {
            Ok(Some(field)) => {
                if field.name() == Some("file") {
                    let file_name = field.file_name().unwrap_or("").to_string();
                    if !file_name.to_lowercase().ends_with(".pdf") {
                        return error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "Solo se acepta PDF.");
                    }
                    match field.bytes().await {
                        Ok(bytes) => {
                            if bytes.len() > MAX_FILE_BYTES {
                                return error(
                                    StatusCode::PAYLOAD_TOO_LARGE,
                                    "Archivo demasiado grande.",
                                );
                            }
                            file_bytes = Some(bytes.to_vec());
                        }
                        Err(_) => {
                            return error(StatusCode::BAD_REQUEST, "No se pudo leer el archivo.");
                        }
                    }
                }
            }
            Ok(None) => break,
            Err(_) => return error(StatusCode::BAD_REQUEST, "Multipart inválido."),
        }
    }

    let Some(pdf) = file_bytes else {
        return error(StatusCode::BAD_REQUEST, "Falta el campo file.");
    };

    let permit = match state.inspect_semaphore.acquire().await {
        Ok(p) => p,
        Err(_) => return error(StatusCode::SERVICE_UNAVAILABLE, "Worker ocupado."),
    };
    let result = tokio::task::spawn_blocking(move || inspect_pdf_in_background(pdf)).await;
    drop(permit);

    match result {
        Ok(Ok(text)) => Json(json!({ "text": text })).into_response(),
        Ok(Err(InspectError::Process(message))) => {
            error(StatusCode::UNPROCESSABLE_ENTITY, &message)
        }
        Ok(Err(InspectError::Internal(message))) => {
            error(StatusCode::INTERNAL_SERVER_ERROR, &message)
        }
        Err(e) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("Worker error: {e}"),
        ),
    }
}

#[tokio::main]
async fn main() {
    let token = std::env::var("WORKER_TOKEN").expect("WORKER_TOKEN es obligatorio");
    let port = std::env::var("PORT").unwrap_or_else(|_| "10000".to_string());
    let state = AppState {
        token: Arc::new(token),
        semaphore: Arc::new(Semaphore::new(1)),
        inspect_semaphore: Arc::new(Semaphore::new(INSPECT_CONCURRENCY)),
    };
    let app = Router::new()
        .route("/health", get(health))
        .route("/convert", post(convert))
        .route("/inspect", post(inspect))
        .layer(DefaultBodyLimit::max(20 * 1024 * 1024))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind(format!("0.0.0.0:{port}"))
        .await
        .expect("No se pudo abrir el puerto");
    println!("boletines-worker escuchando en 0.0.0.0:{port}");
    axum::serve(listener, app).await.expect("Worker caído");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Construye un PDF de una página con offsets de xref correctos.
    /// `content_stream` debe ser el contenido crudo del stream (p. ej. `BT ... Tj ET`).
    fn build_pdf(content_stream: &str) -> Vec<u8> {
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>".to_string(),
            format!(
                "<< /Length {} >>\nstream\n{content_stream}endstream",
                content_stream.len()
            ),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
        ];

        let mut out = String::from("%PDF-1.4\n");
        let mut offsets = Vec::with_capacity(objects.len());
        for (i, object) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.push_str(&format!("{} 0 obj\n{object}\nendobj\n", i + 1));
        }
        let xref_offset = out.len();
        out.push_str(&format!("xref\n0 {}\n", objects.len() + 1));
        out.push_str("0000000000 65535 f \n");
        for offset in &offsets {
            out.push_str(&format!("{offset:010} 00000 n \n"));
        }
        out.push_str(&format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
            objects.len() + 1
        ));
        out.into_bytes()
    }

    fn pdftotext_available() -> bool {
        Command::new("pdftotext")
            .arg("-v")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    #[test]
    fn extracts_text_from_pdf() {
        if !pdftotext_available() {
            eprintln!("pdftotext no está instalado; se omite el test");
            return;
        }
        let pdf = build_pdf("BT\n/F1 24 Tf\n72 720 Td\n(Hola boletin) Tj\nET\n");
        let text = inspect_pdf_in_background(pdf).expect("debería extraer texto");
        assert!(text.contains("Hola boletin"), "texto extraído: {text:?}");
    }

    #[test]
    fn returns_empty_text_for_blank_pdf() {
        if !pdftotext_available() {
            eprintln!("pdftotext no está instalado; se omite el test");
            return;
        }
        let pdf = build_pdf("");
        let text = inspect_pdf_in_background(pdf).expect("PDF en blanco válido");
        assert_eq!(text, "");
    }

    #[test]
    fn reports_process_error_for_corrupt_pdf() {
        if !pdftotext_available() {
            eprintln!("pdftotext no está instalado; se omite el test");
            return;
        }
        let err = inspect_pdf_in_background(b"esto no es un PDF".to_vec())
            .expect_err("debería fallar con un PDF inválido");
        assert!(
            matches!(err, InspectError::Process(_)),
            "error inesperado: {err:?}"
        );
    }
}
