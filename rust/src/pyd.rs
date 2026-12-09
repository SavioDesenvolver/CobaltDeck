//! Validação de corpo no formato do FastAPI/Pydantic 2 (`app/main.py`).
//!
//! O Python recebe `BaseModel`s e o Pydantic devolve 422 com
//! `{"detail": [{type, loc, msg, input[, ctx]}, …]}` — um erro por campo, na
//! ordem de definição do modelo, com coerção *lax* (bool→float, "8"→int,
//! "true"→bool etc.). Este módulo reproduz isso para os mesmos campos.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Map, Value};

/// 422 com a lista de erros acumulada (na ordem dos campos do modelo).
pub fn erro_422(erros: Vec<Value>) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({ "detail": erros })),
    )
        .into_response()
}

fn add(
    erros: &mut Vec<Value>,
    tipo: &str,
    loc: Value,
    msg: &str,
    input: &Value,
    ctx: Option<Value>,
) {
    let mut e = json!({ "type": tipo, "loc": loc, "msg": msg, "input": input });
    if let Some(c) = ctx {
        e["ctx"] = c;
    }
    erros.push(e);
}

/// Faz o parse do corpo. Corpo vazio não é `json_invalid`: o FastAPI devolve
/// um `missing` com `loc: ["body"]` e `input: null`. Erro de sintaxe vira
/// `json_invalid` com a MESMA mensagem/posição do decoder do CPython.
pub fn parse(body: &[u8]) -> Result<Value, Response> {
    if body.iter().all(|b| b.is_ascii_whitespace()) {
        return Err(erro_422(vec![json!({
            "type": "missing", "loc": ["body"], "msg": "Field required", "input": Value::Null,
        })]));
    }
    match serde_json::from_slice::<Value>(body) {
        Ok(v) => Ok(v),
        Err(_) => match python_json_scan(body) {
            // Exotopia aceita pelo CPython mas não pelo serde (Infinity/NaN).
            Ok(()) => Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "detail": "JSON inválido." })),
            )
                .into_response()),
            Err((msg, pos)) => Err(erro_422(vec![json!({
                "type": "json_invalid",
                "loc": ["body", pos],
                "msg": "JSON decode error",
                "input": {},
                "ctx": { "error": msg },
            })])),
        },
    }
}

/// Verificação de sintaxe com as mensagens e posições do `json` do CPython
/// (que o FastAPI repassa no `ctx.error`). Devolve (mensagem, índice do char).
fn python_json_scan(doc: &[u8]) -> Result<(), (String, usize)> {
    struct S<'a> {
        b: &'a [u8],
        i: usize,
    }
    impl<'a> S<'a> {
        fn ws(&mut self) {
            while matches!(self.b.get(self.i), Some(b' ' | b'\t' | b'\n' | b'\r')) {
                self.i += 1;
            }
        }
        fn valor(&mut self) -> Result<(), (String, usize)> {
            self.ws();
            match self.b.get(self.i) {
                None => Err(("Expecting value".into(), self.i)),
                Some(b'{') => self.objeto(),
                Some(b'[') => self.lista(),
                Some(b'"') => self.string().map(|_| ()),
                Some(b't') if self.b[self.i..].starts_with(b"true") => {
                    self.i += 4;
                    Ok(())
                }
                Some(b'f') if self.b[self.i..].starts_with(b"false") => {
                    self.i += 5;
                    Ok(())
                }
                Some(b'n') if self.b[self.i..].starts_with(b"null") => {
                    self.i += 4;
                    Ok(())
                }
                // Constantes aceitas pelo CPython por padrão (não-JSON padrão).
                Some(b'N') if self.b[self.i..].starts_with(b"NaN") => {
                    self.i += 3;
                    Ok(())
                }
                Some(b'I') if self.b[self.i..].starts_with(b"Infinity") => {
                    self.i += 8;
                    Ok(())
                }
                Some(b'-') if self.b[self.i..].starts_with(b"-Infinity") => {
                    self.i += 9;
                    Ok(())
                }
                Some(c) if *c == b'-' || c.is_ascii_digit() => self.numero(),
                Some(_) => Err(("Expecting value".into(), self.i)),
            }
        }
        fn numero(&mut self) -> Result<(), (String, usize)> {
            let inicio = self.i;
            if self.b.get(self.i) == Some(&b'-') {
                self.i += 1;
            }
            match self.b.get(self.i) {
                Some(b'0') => self.i += 1,
                Some(c) if c.is_ascii_digit() => {
                    while matches!(self.b.get(self.i), Some(c) if c.is_ascii_digit()) {
                        self.i += 1;
                    }
                }
                _ => return Err(("Expecting value".into(), inicio)),
            }
            if self.b.get(self.i) == Some(&b'.') {
                self.i += 1;
                let antes = self.i;
                while matches!(self.b.get(self.i), Some(c) if c.is_ascii_digit()) {
                    self.i += 1;
                }
                if self.i == antes {
                    return Err(("Expecting value".into(), antes));
                }
            }
            if matches!(self.b.get(self.i), Some(b'e' | b'E')) {
                self.i += 1;
                if matches!(self.b.get(self.i), Some(b'+' | b'-')) {
                    self.i += 1;
                }
                let antes = self.i;
                while matches!(self.b.get(self.i), Some(c) if c.is_ascii_digit()) {
                    self.i += 1;
                }
                if self.i == antes {
                    return Err(("Expecting value".into(), antes));
                }
            }
            Ok(())
        }
        fn string(&mut self) -> Result<(), (String, usize)> {
            let inicio = self.i;
            self.i += 1; // abre aspas
            loop {
                match self.b.get(self.i) {
                    None => return Err(("Unterminated string starting at".into(), inicio)),
                    Some(b'"') => {
                        self.i += 1;
                        return Ok(());
                    }
                    Some(b'\\') => {
                        let esc = self.i + 1;
                        match self.b.get(esc) {
                            None => return Err(("Unterminated string starting at".into(), inicio)),
                            Some(b'u') => {
                                let hex = esc + 1;
                                if self.b.get(hex..hex + 4).map_or(true, |s| {
                                    !s.iter().all(|c| c.is_ascii_hexdigit())
                                }) {
                                    return Err(("Invalid \\uXXXX escape".into(), esc));
                                }
                                self.i = hex + 4;
                            }
                            Some(c) if matches!(c, b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => {
                                self.i = esc + 1;
                            }
                            // CPython aponta para a própria barra invertida.
                            Some(_) => return Err(("Invalid \\escape".into(), esc - 1)),
                        }
                    }
                    Some(c) if *c < 0x20 => {
                        return Err(("Invalid control character at".into(), self.i));
                    }
                    Some(_) => self.i += 1,
                }
            }
        }
        fn objeto(&mut self) -> Result<(), (String, usize)> {
            self.i += 1; // '{'
            self.ws();
            if self.b.get(self.i) == Some(&b'}') {
                self.i += 1;
                return Ok(());
            }
            loop {
                self.ws();
                if self.b.get(self.i) != Some(&b'"') {
                    return Err((
                        "Expecting property name enclosed in double quotes".into(),
                        self.i,
                    ));
                }
                self.string()?;
                self.ws();
                if self.b.get(self.i) != Some(&b':') {
                    return Err(("Expecting ':' delimiter".into(), self.i));
                }
                self.i += 1;
                self.valor()?;
                self.ws();
                match self.b.get(self.i) {
                    Some(b',') => {
                        let virgula = self.i;
                        self.i += 1;
                        self.ws();
                        if self.b.get(self.i) == Some(&b'}') {
                            return Err((
                                "Illegal trailing comma before end of object".into(),
                                virgula,
                            ));
                        }
                    }
                    Some(b'}') => {
                        self.i += 1;
                        return Ok(());
                    }
                    _ => return Err(("Expecting ',' delimiter".into(), self.i)),
                }
            }
        }
        fn lista(&mut self) -> Result<(), (String, usize)> {
            self.i += 1; // '['
            self.ws();
            if self.b.get(self.i) == Some(&b']') {
                self.i += 1;
                return Ok(());
            }
            loop {
                self.valor()?;
                self.ws();
                match self.b.get(self.i) {
                    Some(b',') => {
                        let virgula = self.i;
                        self.i += 1;
                        self.ws();
                        if self.b.get(self.i) == Some(&b']') {
                            return Err((
                                "Illegal trailing comma before end of array".into(),
                                virgula,
                            ));
                        }
                    }
                    Some(b']') => {
                        self.i += 1;
                        return Ok(());
                    }
                    _ => return Err(("Expecting ',' delimiter".into(), self.i)),
                }
            }
        }
    }

    let mut s = S { b: doc, i: 0 };
    s.valor()?;
    s.ws();
    if s.i < doc.len() {
        return Err(("Extra data".into(), s.i));
    }
    Ok(())
}

/// O modelo exige um objeto JSON (`model_attributes_type`).
pub fn objeto(v: &Value) -> Result<&Map<String, Value>, Response> {
    v.as_object().ok_or_else(|| {
        erro_422(vec![json!({
            "type": "model_attributes_type",
            "loc": ["body"],
            "msg": "Input should be a valid dictionary or object to extract fields from",
            "input": v,
        })])
    })
}

fn missing(erros: &mut Vec<Value>, campo: &str, obj: &Map<String, Value>) {
    add(
        erros,
        "missing",
        json!(["body", campo]),
        "Field required",
        &Value::Object(obj.clone()),
        None,
    );
}

/// `str` obrigatório; Pydantic não converte números para string e `null`
/// explícito vira `string_type` (só a AUSÊNCIA do campo é `missing`).
pub fn req_str(obj: &Map<String, Value>, campo: &str, erros: &mut Vec<Value>) -> Option<String> {
    match obj.get(campo) {
        None => {
            missing(erros, campo, obj);
            None
        }
        Some(v) if v.is_string() => v.as_str().map(str::to_string),
        Some(v) => {
            add(
                erros,
                "string_type",
                json!(["body", campo]),
                "Input should be a valid string",
                v,
                None,
            );
            None
        }
    }
}

/// `str | None` (com padrão): ausente/null → None; tipo errado → erro.
pub fn opt_str(obj: &Map<String, Value>, campo: &str, erros: &mut Vec<Value>) -> Option<Option<String>> {
    match obj.get(campo) {
        None | Some(Value::Null) => Some(None),
        Some(v) if v.is_string() => Some(v.as_str().map(str::to_string)),
        Some(v) => {
            add(
                erros,
                "string_type",
                json!(["body", campo]),
                "Input should be a valid string",
                v,
                None,
            );
            None
        }
    }
}

/// `bool | None` com coerção lax do Pydantic (str "true"/"1"/"on"…, int 0/1).
pub fn opt_bool(obj: &Map<String, Value>, campo: &str, erros: &mut Vec<Value>) -> Option<Option<bool>> {
    let Some(v) = obj.get(campo) else {
        return Some(None);
    };
    match v {
        Value::Null => Some(None),
        Value::Bool(b) => Some(Some(*b)),
        Value::Number(n) => match n.as_f64() {
            Some(0.0) => Some(Some(false)),
            Some(1.0) => Some(Some(true)),
            _ => {
                bool_erro(erros, campo, v);
                None
            }
        },
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "t" | "yes" | "y" | "on" => Some(Some(true)),
            "0" | "false" | "f" | "no" | "n" | "off" => Some(Some(false)),
            _ => {
                bool_erro(erros, campo, v);
                None
            }
        },
        _ => {
            bool_erro(erros, campo, v);
            None
        }
    }
}

fn bool_erro(erros: &mut Vec<Value>, campo: &str, v: &Value) {
    add(
        erros,
        "bool_parsing",
        json!(["body", campo]),
        "Input should be a valid boolean, unable to interpret input",
        v,
        None,
    );
}

/// `str` com padrão: ausente → padrão; `null`/tipo errado → `string_type`.
pub fn str_padrao(obj: &Map<String, Value>, campo: &str, padrao: &str, erros: &mut Vec<Value>) -> Option<String> {
    match obj.get(campo) {
        None => Some(padrao.to_string()),
        Some(v) if v.is_string() => v.as_str().map(str::to_string),
        Some(v) => {
            add(
                erros,
                "string_type",
                json!(["body", campo]),
                "Input should be a valid string",
                v,
                None,
            );
            None
        }
    }
}

/// `bool` com padrão: ausente → padrão; `null` → `bool_type`; literal
/// inválido (str/int) → `bool_parsing`.
pub fn bool_padrao(obj: &Map<String, Value>, campo: &str, padrao: bool, erros: &mut Vec<Value>) -> Option<bool> {
    match obj.get(campo) {
        None => Some(padrao),
        Some(Value::Bool(b)) => Some(*b),
        Some(Value::Number(n)) => match n.as_f64() {
            Some(0.0) => Some(false),
            Some(1.0) => Some(true),
            _ => {
                bool_erro(erros, campo, obj.get(campo).unwrap());
                None
            }
        },
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "t" | "yes" | "y" | "on" => Some(true),
            "0" | "false" | "f" | "no" | "n" | "off" => Some(false),
            _ => {
                bool_erro(erros, campo, obj.get(campo).unwrap());
                None
            }
        },
        Some(v) => {
            add(
                erros,
                "bool_type",
                json!(["body", campo]),
                "Input should be a valid boolean",
                v,
                None,
            );
            None
        }
    }
}

/// `list[str]` com padrão: ausente → padrão; `null` → `list_type`.
pub fn list_padrao(obj: &Map<String, Value>, campo: &str, padrao: Vec<String>, erros: &mut Vec<Value>) -> Option<Vec<String>> {
    match obj.get(campo) {
        None => Some(padrao),
        Some(_) => req_str_list(obj, campo, erros),
    }
}

/// `float | None` com coerção lax (int, bool, "1.5"; recusa "abc" e listas).
pub fn opt_f64(obj: &Map<String, Value>, campo: &str, erros: &mut Vec<Value>) -> Option<Option<f64>> {
    let Some(v) = obj.get(campo) else {
        return Some(None);
    };
    match v {
        Value::Null => Some(None),
        Value::Number(n) => Some(n.as_f64()),
        Value::Bool(b) => Some(Some(if *b { 1.0 } else { 0.0 })),
        Value::String(s) => match s.trim().parse::<f64>() {
            Ok(x) => Some(Some(x)),
            Err(_) => {
                add(
                    erros,
                    "float_parsing",
                    json!(["body", campo]),
                    "Input should be a valid number, unable to parse string as a number",
                    v,
                    None,
                );
                None
            }
        },
        _ => {
            add(
                erros,
                "float_type",
                json!(["body", campo]),
                "Input should be a valid number",
                v,
                None,
            );
            None
        }
    }
}

/// `int | None` com coerção lax (float integral, bool, "80"; recusa 8.7).
pub fn opt_i64(obj: &Map<String, Value>, campo: &str, erros: &mut Vec<Value>) -> Option<Option<i64>> {
    let Some(v) = obj.get(campo) else {
        return Some(None);
    };
    match v {
        Value::Null => Some(None),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                return Some(Some(i));
            }
            match n.as_f64() {
                Some(f) if f.fract() == 0.0 => Some(Some(f as i64)),
                Some(_) => {
                    add(
                        erros,
                        "int_from_float",
                        json!(["body", campo]),
                        "Input should be a valid integer, got a number with a fractional part",
                        v,
                        None,
                    );
                    None
                }
                None => {
                    int_erro(erros, campo, v);
                    None
                }
            }
        }
        Value::Bool(b) => Some(Some(if *b { 1 } else { 0 })),
        Value::String(s) => match s.trim().parse::<i64>() {
            Ok(i) => Some(Some(i)),
            Err(_) => {
                int_erro(erros, campo, v);
                None
            }
        },
        _ => {
            int_erro(erros, campo, v);
            None
        }
    }
}

fn int_erro(erros: &mut Vec<Value>, campo: &str, v: &Value) {
    add(
        erros,
        "int_parsing",
        json!(["body", campo]),
        "Input should be a valid integer, unable to parse string as an integer",
        v,
        None,
    );
}

/// `list[str]` obrigatório; itens não-string viram erro com índice no `loc`;
/// `null` explícito é `list_type` (só a ausência é `missing`).
pub fn req_str_list(obj: &Map<String, Value>, campo: &str, erros: &mut Vec<Value>) -> Option<Vec<String>> {
    match obj.get(campo) {
        None => {
            missing(erros, campo, obj);
            None
        }
        Some(Value::Null) => {
            add(
                erros,
                "list_type",
                json!(["body", campo]),
                "Input should be a valid list",
                &Value::Null,
                None,
            );
            None
        }
        Some(Value::Array(itens)) => {
            let mut out = Vec::with_capacity(itens.len());
            let mut ok = true;
            for (i, item) in itens.iter().enumerate() {
                match item.as_str() {
                    Some(s) => out.push(s.to_string()),
                    None => {
                        add(
                            erros,
                            "string_type",
                            json!(["body", campo, i]),
                            "Input should be a valid string",
                            item,
                            None,
                        );
                        ok = false;
                    }
                }
            }
            if ok { Some(out) } else { None }
        }
        Some(v) => {
            add(
                erros,
                "list_type",
                json!(["body", campo]),
                "Input should be a valid list",
                v,
                None,
            );
            None
        }
    }
}

