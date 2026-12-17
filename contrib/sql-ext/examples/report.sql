WITH customers(id, region) AS (
    VALUES (1, 'east'), (2, 'west'), (3, 'east'), (4, 'north')
), orders(customer, price, quantity) AS (
    VALUES (1, 12, 3), (1, 5, 4), (2, 15, 1), (3, NULL, 1)
)
SELECT c.region, count(*) AS lines, count(o.price) AS priced,
       sum(o.price * o.quantity) AS revenue,
       min(o.price) AS low, max(o.price) AS high, avg(o.price) AS mean_price
FROM customers AS c LEFT JOIN orders AS o ON c.id = o.customer
WHERE NOT (o.quantity < 1) OR o.quantity IS NULL
GROUP BY c.region
ORDER BY revenue DESC NULLS LAST, region
LIMIT 3;
