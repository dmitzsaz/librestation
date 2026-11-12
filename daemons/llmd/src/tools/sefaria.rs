//! Sefaria's public read-only API, from internal/tools/sefaria.go.
use super::*;
use url::Url;

fn ref_url(reference: &str) -> String {
    format!(
        "https://www.sefaria.org/{}",
        escape(&reference.replace(' ', "_"))
    )
}

fn escape(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes())
        .collect::<String>()
        .replace('+', "%20")
}

fn limit_text(v: &Value, budget: &mut usize, truncated: &mut bool) -> Value {
    match v {
        Value::String(s) => {
            let s = page::plain(s);
            let length = s.chars().count();
            let result: String = s.chars().take(*budget).collect();
            if length > *budget {
                *truncated = true;
            }
            *budget = budget.saturating_sub(length);
            json!(result)
        }
        Value::Array(a) => {
            let mut out = Vec::new();
            for child in a {
                if *budget == 0 {
                    *truncated = true;
                    break;
                }
                out.push(limit_text(child, budget, truncated));
            }
            json!(out)
        }
        _ => Value::Null,
    }
}

fn search_output(v: &Value, query: &str, corpus: &str, max: usize) -> Result<Value, String> {
    if !v["hits"].is_object() {
        return Err("Sefaria search response is missing hits".into());
    }
    let results:Vec<_> = v["hits"]["hits"].as_array().into_iter().flatten().filter_map(|hit| {
        let s = &hit["_source"];
        let reference = string(s,"ref");
        if reference.is_empty() { return None }
        let highlight = hit["highlight"]["naive_lemmatizer"].as_array().map(|a|a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" … ")).unwrap_or_default();
        let snippet = page::plain(if highlight.is_empty() {string(s,"exact")} else {&highlight});
        let snippet = if snippet.chars().count()>1500 { format!("{} …",snippet.chars().take(1500).collect::<String>()) } else { snippet };
        Some(json!({"ref":reference,"he_ref":string(s,"heRef"),"url":ref_url(reference),"categories":s.get("categories").cloned().unwrap_or(json!([])),"language":string(s,"lang"),"version":string(s,"version"),"snippet":snippet}))
    }).take(max).collect();
    Ok(
        json!({"query":query,"corpus":corpus,"total":v["hits"]["total"],"results":results,"partial":v["timed_out"].as_bool().unwrap_or(false)||v["_shards"]["failed"].as_u64().unwrap_or(0)>0}),
    )
}

fn text_output(mut v: Value) -> Result<Value, String> {
    let reference = string(&v, "ref").to_string();
    if reference.is_empty() || v["versions"].as_array().is_none_or(Vec::is_empty) {
        return Err("Sefaria has no text for the requested reference/language; try a specific section reference or another language".into());
    }
    let mut truncated = false;
    let mut versions = Vec::new();
    for version in v["versions"].as_array_mut().unwrap() {
        let text = limit_text(&version["text"], &mut 12000, &mut truncated);
        versions.push(json!({"versionTitle":string(version,"versionTitle"),"actualLanguage":string(version,"actualLanguage"),"languageFamilyName":string(version,"languageFamilyName"),"license":string(version,"license"),"text":text}));
    }
    Ok(
        json!({"ref":reference,"he_ref":v["heRef"],"url":ref_url(&reference),"categories":v["categories"],"sections":v["sections"],"to_sections":v["toSections"],"versions":versions,"warnings":v["warnings"],"truncated":truncated}),
    )
}

impl Tools {
    fn sefaria_request(&self, url: &str, body: Option<Value>) -> Result<Value, String> {
        let req = ureq::http::Request::builder()
            .method(if body.is_some() { "POST" } else { "GET" })
            .uri(url)
            .header("Accept", "application/json")
            .header("User-Agent", "librestation-llmd/0.1 (Sefaria reader)");
        let req = if body.is_some() {
            req.header("Content-Type", "application/json")
        } else {
            req
        };
        let req = req
            .body(body.map(|v| v.to_string()).unwrap_or_default())
            .map_err(|e| e.to_string())?;
        let request = self
            .agent
            .configure_request(req)
            .timeout_global(Some(self.search_timeout))
            .build();
        let response = self
            .agent
            .run(request)
            .map_err(|e| format!("request Sefaria: {e}"))?;
        let v = json_response(response)?;
        if v.get("error").is_some_and(|v| !v.is_null()) {
            return Err("Sefaria API rejected the query/reference".into());
        }
        Ok(v)
    }

    pub(super) fn sefaria_search(&self, a: &Value) -> Result<Value, String> {
        let query = required(a, "query")?;
        let corpus = match a["corpus"].as_str().unwrap_or("") {
            "" | "all" => "all",
            "torah" => "torah",
            "halakha" => "halakha",
            _ => return Err("sefaria_search corpus must be torah, halakha or all".into()),
        };
        let filters = match corpus {
            "torah" => vec!["Tanakh/Torah"],
            "halakha" => vec!["Halakhah"],
            _ => vec![],
        };
        let max = positive(a, "max_results", 5, 10);
        let body = json!({"query":query,"type":"text","field":"naive_lemmatizer","size":max,"slop":10,"sort_method":"score","sort_fields":["pagesheetrank"],"filters":filters,"source_proj":true});
        let v = self.sefaria_request(
            &format!("{}/api/search-wrapper", self.sefaria_base),
            Some(body),
        )?;
        search_output(&v, query, corpus, max)
    }

    pub(super) fn sefaria_text(&self, a: &Value) -> Result<Value, String> {
        let reference = required(a, "ref")?;
        let languages = match a["language"].as_str().unwrap_or("") {
            "" | "both" => vec!["hebrew", "english"],
            lang @ ("hebrew" | "english" | "russian") => vec![lang],
            _ => {
                return Err(
                    "sefaria_get_text language must be both, hebrew, english or russian".into(),
                )
            }
        };
        let mut url = Url::parse(&format!(
            "{}/api/v3/texts/{}",
            self.sefaria_base,
            escape(reference)
        ))
        .map_err(|_| "invalid Sefaria base URL")?;
        url.query_pairs_mut()
            .append_pair("return_format", "text_only");
        for lang in languages {
            url.query_pairs_mut().append_pair("version", lang);
        }
        text_output(self.sefaria_request(url.as_str(), None)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preserves_jagged_arrays_and_per_version_budget() {
        let mut truncated = false;
        assert_eq!(
            limit_text(
                &json!([["<b>אב</b>", "c"], ["def"]]),
                &mut 4,
                &mut truncated
            ),
            json!([["אב", "c"], ["d"]])
        );
        assert!(truncated);
        assert_eq!(
            ref_url("Genesis 1:1"),
            "https://www.sefaria.org/Genesis_1%3A1"
        );
        let out = text_output(json!({"ref":"Genesis 1:1","versions":[{"text":["a".repeat(12001)]},{"text":["b".repeat(12001)]}]})).unwrap();
        assert_eq!(out["versions"][1]["text"][0].as_str().unwrap().len(), 12000);
        assert_eq!(out["truncated"], true);
    }
    #[test]
    fn normalizes_search_html_and_partial_shards() {
        let out=search_output(&json!({"hits":{"total":{"value":1},"hits":[{"_source":{"ref":"Genesis 1:1","exact":"<b>In</b> the beginning"}}]},"_shards":{"failed":1}}),"beginning","torah",5).unwrap();
        assert_eq!(out["results"][0]["snippet"], "In the beginning");
        assert_eq!(out["partial"], true);
        assert!(search_output(&json!({}), "x", "all", 5).is_err());
    }
}
