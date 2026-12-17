WITH orders(price, quantity) AS (
    VALUES (12, 3), (8, 1), (5, 4), (15, NULL)
), lines AS (
    SELECT price * quantity AS amount FROM orders
)
SELECT sum(amount) AS revenue FROM lines WHERE amount >= 20;
