    FROM article_ai_results r
    WHERE r.article_id = a.id AND r.state = 'succeeded'
      AND r.keep_decision = 1 AND r.importance_score >= $1
    ORDER BY r.importance_score DESC, r.id ASC
    LIMIT 1
)
