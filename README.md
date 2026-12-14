# Boletines Worker

Worker mínimo en Rust + LibreOffice para convertir DOCX de boletines a PDF.

- `GET /health`
- `POST /convert` multipart `file` (DOCX), header `x-worker-token`.
- Un DOCX por request; el split por estudiante lo hace la app.
- Convierte con LibreOffice headless, en serie (semáforo 1), y borra temporales.
- Fuentes métricas compatibles: Liberation (Arial/Times), Carlito (Calibri),
  Caladea (Cambria).
