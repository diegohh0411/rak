use std::sync::OnceLock;

use reqwest::blocking::Client;
use serde_json::{Value, json};

use super::credentials::LeetcodeCredentials;
use super::models::{CheckResult, QuestionDetail, QuestionSummary};

const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/122.0.0.0 Safari/537.36";
const BASE_URL: &str = "https://leetcode.com";
const GRAPHQL_URL: &str = "https://leetcode.com/graphql";

pub struct LeetcodeClient {
    client: Client,
    creds: Option<LeetcodeCredentials>,
    /// Lazily fetched from the LeetCode homepage when credentials lack a csrf_token.
    csrf_fallback: OnceLock<String>,
}

impl LeetcodeClient {
    pub fn new(creds: Option<LeetcodeCredentials>) -> Result<Self, String> {
        let client = Client::builder()
            .user_agent(USER_AGENT)
            .build()
            .map_err(|e| format!("failed to build HTTP client: {e}"))?;
        Ok(Self {
            client,
            creds,
            csrf_fallback: OnceLock::new(),
        })
    }

    // -----------------------------------------------------------------------
    // Auth helpers
    // -----------------------------------------------------------------------

    /// CSRF token to use for requests. Prefers the one from credentials;
    /// falls back to lazily fetching one from the LeetCode homepage.
    fn csrf(&self) -> &str {
        if let Some(c) = &self.creds
            && !c.csrf_token.is_empty()
        {
            return &c.csrf_token;
        }
        self.csrf_fallback.get_or_init(|| {
            self.client
                .get(format!("{BASE_URL}/"))
                .send()
                .ok()
                .and_then(|r| {
                    r.headers().get_all("set-cookie").iter().find_map(|v| {
                        let s = v.to_str().ok()?;
                        let part = s.split(';').next()?;
                        let (k, val) = part.split_once('=')?;
                        if k.trim() == "csrftoken" {
                            Some(val.trim().to_string())
                        } else {
                            None
                        }
                    })
                })
                .unwrap_or_default()
        })
    }

    fn cookie_header(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(c) = &self.creds
            && !c.session.is_empty()
        {
            parts.push(format!("LEETCODE_SESSION={}", c.session));
        }
        let csrf = self.csrf();
        if !csrf.is_empty() {
            parts.push(format!("csrftoken={csrf}"));
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join("; "))
        }
    }

    // -----------------------------------------------------------------------
    // HTTP primitives
    // -----------------------------------------------------------------------

    fn post_graphql(&self, body: Value) -> Result<Value, String> {
        let csrf = self.csrf().to_string();
        let mut req = self
            .client
            .post(GRAPHQL_URL)
            .header("Content-Type", "application/json")
            .header("Referer", BASE_URL)
            .header("x-csrftoken", &csrf);

        if let Some(cookie) = self.cookie_header() {
            req = req.header("Cookie", cookie);
        }

        let resp = req
            .json(&body)
            .send()
            .map_err(|e| format!("HTTP request failed: {e}"))?;

        if !resp.status().is_success() {
            return Err(format!("LeetCode API returned HTTP {}", resp.status()));
        }

        resp.json::<Value>()
            .map_err(|e| format!("JSON decode failed: {e}"))
    }

    fn post_json(&self, url: &str, body: Value) -> Result<Value, String> {
        let csrf = self.csrf().to_string();
        let mut req = self
            .client
            .post(url)
            .header("Content-Type", "application/json")
            .header("Referer", BASE_URL)
            .header("x-csrftoken", &csrf);

        if let Some(cookie) = self.cookie_header() {
            req = req.header("Cookie", cookie);
        }

        let resp = req
            .json(&body)
            .send()
            .map_err(|e| format!("HTTP request failed: {e}"))?;

        if !resp.status().is_success() {
            return Err(format!("HTTP {} on POST {url}", resp.status()));
        }

        resp.json::<Value>()
            .map_err(|e| format!("JSON decode failed: {e}"))
    }

    fn get_json(&self, url: &str) -> Result<Value, String> {
        let csrf = self.csrf().to_string();
        let mut req = self
            .client
            .get(url)
            .header("Referer", BASE_URL)
            .header("x-csrftoken", &csrf);

        if let Some(cookie) = self.cookie_header() {
            req = req.header("Cookie", cookie);
        }

        let resp = req
            .send()
            .map_err(|e| format!("HTTP request failed: {e}"))?;

        if !resp.status().is_success() {
            return Err(format!("HTTP {} on GET {url}", resp.status()));
        }

        resp.json::<Value>()
            .map_err(|e| format!("JSON decode failed: {e}"))
    }

    // -----------------------------------------------------------------------
    // Problem list
    // -----------------------------------------------------------------------

    /// Fetch all problems via LeetCode's GraphQL `questionList` query.
    pub fn fetch_all_problems(&self) -> Result<Vec<QuestionSummary>, String> {
        self.fetch_all_problems_with(|body| self.post_graphql(body))
    }

    fn fetch_all_problems_with<F>(&self, mut post: F) -> Result<Vec<QuestionSummary>, String>
    where
        F: FnMut(Value) -> Result<Value, String>,
    {
        const QUERY: &str = r#"
            query problemsetQuestionList($categorySlug: String, $limit: Int, $skip: Int, $filters: QuestionListFilterInput) {
              problemsetQuestionList: questionList(categorySlug: $categorySlug, limit: $limit, skip: $skip, filters: $filters) {
                total: totalNum
                questions: data {
                  questionFrontendId
                  titleSlug
                  title
                  difficulty
                  topicTags { slug name }
                  status
                }
              }
            }
        "#;
        const PAGE_SIZE: usize = 100;

        #[derive(serde::Deserialize)]
        struct ProblemsetQuestionList {
            total: usize,
            questions: Vec<QuestionSummary>,
        }

        let mut all = Vec::new();
        let mut skip = 0usize;

        loop {
            let body = json!({
                "query": QUERY,
                "variables": {
                    "categorySlug": "",
                    "skip": skip,
                    "limit": PAGE_SIZE,
                    "filters": {}
                }
            });

            let resp = post(body)?;
            let list = resp
                .pointer("/data/problemsetQuestionList")
                .ok_or_else(|| {
                    "problem list response missing data.problemsetQuestionList".to_string()
                })?;

            let page: ProblemsetQuestionList = serde_json::from_value(list.clone())
                .map_err(|e| format!("failed to parse problem list: {e}"))?;

            if page.questions.is_empty() {
                break;
            }

            let count = page.questions.len();
            all.extend(page.questions);
            skip += count;

            if all.len() >= page.total {
                break;
            }
        }

        Ok(all)
    }

    // -----------------------------------------------------------------------
    // Problem detail
    // -----------------------------------------------------------------------

    /// Fetch full detail for a single problem by titleSlug.
    pub fn fetch_question_detail(&self, title_slug: &str) -> Result<QuestionDetail, String> {
        const QUERY: &str = r#"
            query questionData($titleSlug: String!) {
              question(titleSlug: $titleSlug) {
                questionId
                questionFrontendId
                titleSlug
                title
                difficulty
                topicTags { slug name }
                status
                isPaidOnly
                content
                codeSnippets { langSlug code }
                exampleTestcaseList
                exampleTestcases
                sampleTestCase
                metaData
              }
            }
        "#;

        let body = json!({
            "query": QUERY,
            "variables": { "titleSlug": title_slug }
        });

        let resp = self.post_graphql(body)?;

        let question = resp
            .pointer("/data/question")
            .ok_or_else(|| format!("problem '{}' not found", title_slug))?;

        if question.is_null() {
            return Err(format!("problem '{}' not found", title_slug));
        }

        serde_json::from_value(question.clone())
            .map_err(|e| format!("failed to parse question detail: {e}"))
    }

    // -----------------------------------------------------------------------
    // Daily challenge
    // -----------------------------------------------------------------------

    /// Fetch today's daily challenge titleSlug.
    pub fn fetch_daily_slug(&self) -> Result<String, String> {
        const QUERY: &str = r#"
            query dailyChallenge {
              activeDailyCodingChallengeQuestion {
                question {
                  titleSlug
                }
              }
            }
        "#;

        let body = json!({ "query": QUERY, "variables": {} });
        let resp = self.post_graphql(body)?;

        resp.pointer("/data/activeDailyCodingChallengeQuestion/question/titleSlug")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| "failed to read daily challenge titleSlug".to_string())
    }

    // -----------------------------------------------------------------------
    // Submission
    // -----------------------------------------------------------------------

    /// Submit code for a problem. Returns the submission ID.
    /// Requires credentials — returns an error if none are set.
    pub fn submit(
        &self,
        title_slug: &str,
        question_id: &str,
        lang: &str,
        code: &str,
    ) -> Result<u64, String> {
        if self.creds.is_none() {
            return Err(
                "submission requires authentication — run `rak pull` first to set up credentials"
                    .to_string(),
            );
        }

        let url = format!("{BASE_URL}/problems/{title_slug}/submit/");
        let body = json!({
            "lang": lang,
            "question_id": question_id,
            "questionSlug": title_slug,
            "typed_code": code,
        });

        let resp = self.post_json(&url, body)?;

        resp.get("submission_id")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| "submit response missing submission_id".to_string())
    }

    /// Poll `/submissions/detail/{id}/check/` until state == "SUCCESS" or timeout.
    /// Prints dots to stderr while waiting.
    pub fn poll_result(&self, submission_id: u64) -> Result<CheckResult, String> {
        let url = format!("{BASE_URL}/submissions/detail/{submission_id}/check/");
        let max_attempts = 30;

        for attempt in 0..max_attempts {
            if attempt > 0 {
                let delay = if attempt < 5 { 1000 } else { 2000 };
                std::thread::sleep(std::time::Duration::from_millis(delay));
                if !crate::quiet::is_quiet() {
                    eprint!(".");
                }
            }

            let resp = self.get_json(&url)?;
            let result: CheckResult = serde_json::from_value(resp)
                .map_err(|e| format!("failed to parse check result: {e}"))?;

            if result.state == "SUCCESS" {
                return Ok(result);
            }
        }

        Err(format!(
            "submission {submission_id} timed out after {max_attempts} polling attempts"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fetch_all_problems_paginates_until_total() {
        let client = LeetcodeClient::new(None).unwrap();
        let mut skips = Vec::new();

        let problems = client
            .fetch_all_problems_with(|body| {
                let skip = body["variables"]["skip"].as_u64().unwrap();
                skips.push(skip);
                match skip {
                    0 => Ok(json!({
                        "data": {
                            "problemsetQuestionList": {
                                "total": 3,
                                "questions": [
                                    {
                                        "questionFrontendId": "1",
                                        "titleSlug": "two-sum",
                                        "title": "Two Sum",
                                        "difficulty": "Easy",
                                        "topicTags": [{"slug": "array", "name": "Array"}],
                                        "status": "ac"
                                    },
                                    {
                                        "questionFrontendId": "2",
                                        "titleSlug": "add-two-numbers",
                                        "title": "Add Two Numbers",
                                        "difficulty": "Medium",
                                        "topicTags": [],
                                        "status": null
                                    }
                                ]
                            }
                        }
                    })),
                    2 => Ok(json!({
                        "data": {
                            "problemsetQuestionList": {
                                "total": 3,
                                "questions": [
                                    {
                                        "questionFrontendId": "49",
                                        "titleSlug": "group-anagrams",
                                        "title": "Group Anagrams",
                                        "difficulty": "Medium",
                                        "topicTags": [{"slug": "string", "name": "String"}],
                                        "status": "notac"
                                    }
                                ]
                            }
                        }
                    })),
                    other => panic!("unexpected skip {other}"),
                }
            })
            .unwrap();

        assert_eq!(skips, vec![0, 2]);
        assert_eq!(problems.len(), 3);
        assert_eq!(problems[0].frontend_id, "1");
        assert_eq!(problems[0].status.as_deref(), Some("ac"));
        assert_eq!(problems[0].topic_tags.len(), 1);
        assert_eq!(problems[2].frontend_id, "49");
        assert_eq!(problems[2].title_slug, "group-anagrams");
    }

    #[test]
    fn fetch_all_problems_stops_on_empty_page() {
        let client = LeetcodeClient::new(None).unwrap();
        let mut calls = 0;

        let problems = client
            .fetch_all_problems_with(|_body| {
                calls += 1;
                Ok(json!({
                    "data": {
                        "problemsetQuestionList": {
                            "total": 100,
                            "questions": []
                        }
                    }
                }))
            })
            .unwrap();

        assert_eq!(calls, 1);
        assert!(problems.is_empty());
    }

    #[test]
    fn fetch_all_problems_errors_on_missing_data() {
        let client = LeetcodeClient::new(None).unwrap();
        let err = client
            .fetch_all_problems_with(|_body| Ok(json!({ "errors": [{"message": "bad"}] })))
            .unwrap_err();
        assert!(err.contains("missing data.problemsetQuestionList"));
    }
}
