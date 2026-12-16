//! Full-text search of the messages, in the FTS5 index that triggers keep in step with them (see
//! `migrations/0011_message_search.sql`).

use entmoot_proto::wire::ChatMessage;

use super::Database;
use super::chat::{ChatDbError, message_query, page_limit};

/// Maximum permitted length of a message search in Unicode scalar values.
pub const MAX_SEARCH_QUERY_CHARS: usize = 200;

/// Messages found at a time, unless the client asks for another number.
const DEFAULT_PAGE: u32 = 25;

/// Words at least this many bytes long also find longer words that start with them. Shorter ones
/// would find far too much, such as the user IDs in mentions, which all start with `01`.
const MIN_PREFIX_BYTES: usize = 3;

impl Database {
    /// The messages of every channel that have all the words of `query`, newest first, and
    /// whether there are more. With `before_message_id`, only messages sent before that one.
    pub async fn search_messages(
        &self,
        query: &str,
        before_message_id: Option<&str>,
        limit: u32,
    ) -> Result<(Vec<ChatMessage>, bool), ChatDbError> {
        if query.chars().count() > MAX_SEARCH_QUERY_CHARS {
            return Err(ChatDbError::InvalidArgument(format!(
                "search exceeds {MAX_SEARCH_QUERY_CHARS} characters"
            )));
        }
        let Some(expression) = match_expression(query) else {
            return Ok((Vec::new(), false));
        };
        let before_key = match before_message_id.filter(|id| !id.is_empty()) {
            Some(id) => {
                sqlx::query_scalar("SELECT key FROM message_search_keys WHERE message_id = ?1")
                    .bind(id)
                    .fetch_optional(&self.pool)
                    .await?
                    .ok_or(ChatDbError::NotFound("message does not exist"))?
            }
            None => i64::MAX,
        };
        let limit = page_limit(limit, DEFAULT_PAGE);
        // CROSS JOIN makes SQLite start from the index, which yields the newest matches first, so
        // that a common word costs no more than a rare one.
        let rows = sqlx::query(message_query!(
            "FROM message_search \
             CROSS JOIN message_search_keys k ON k.key = message_search.rowid \
             CROSS JOIN messages m ON m.id = k.message_id \
             CROSS JOIN users u ON u.id = m.author_id \
             WHERE message_search MATCH ?1 AND message_search.rowid < ?2 \
             ORDER BY message_search.rowid DESC LIMIT ?3"
        ))
        .bind(expression)
        .bind(before_key)
        .bind(i64::from(limit) + 1)
        .fetch_all(&self.pool)
        .await?;
        Ok(self.page_of_messages(rows, limit).await?)
    }
}

/// The FTS5 expression matching messages with every word of `query`, or `None` if it has no
/// words. Each word is quoted, so nothing in it is taken for FTS5 syntax.
fn match_expression(query: &str) -> Option<String> {
    let words: Vec<String> = query
        .split(|c: char| c.is_whitespace() || c.is_control())
        .map(|word| word.trim_matches(|c: char| !c.is_alphanumeric()))
        .filter(|word| !word.is_empty())
        .map(|word| {
            let prefix = if word.len() >= MIN_PREFIX_BYTES {
                "*"
            } else {
                ""
            };
            format!("\"{}\"{prefix}", word.replace('"', "\"\""))
        })
        .collect();
    (!words.is_empty()).then(|| words.join(" "))
}

#[cfg(test)]
mod tests {
    use super::match_expression;

    #[test]
    fn queries_become_quoted_words() {
        let expression = |query| match_expression(query).unwrap_or_default();
        assert_eq!(expression("stream  audio"), r#""stream"* "audio"*"#);
        assert_eq!(expression("is it 01 på"), r#""is" "it" "01" "på"*"#);
        // FTS5 syntax is just text.
        assert_eq!(
            expression(r#"NOT (say"hi" OR *) -^"#),
            r#""NOT"* "say""hi"* "OR""#
        );
        assert_eq!(expression("null\0byte"), r#""null"* "byte"*"#);
        assert_eq!(match_expression(" -> 🎉 \" "), None);
    }
}
