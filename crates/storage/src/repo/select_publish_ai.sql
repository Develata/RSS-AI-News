SELECT a.id AS article_id,
       aar.id AS article_ai_result_id,
       a.title,
       a.canonical_link,
       COALESCE(aar.summary, '') AS summary,
       COALESCE(aar.tags_json, '[]') AS tags_json,
       aar.importance_score,
       fs.display_name AS source_display_name,
       fs.category_key,
       fe.published_at
FROM articles a
