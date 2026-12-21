-- Repeat one event (goal) until action 1. The host sets a hard iteration limit.
SELECT current_value+1 AS next_value, goal FROM step;
SELECT next_value, CASE WHEN next_value>=goal THEN 1 ELSE 0 END AS action FROM step;
