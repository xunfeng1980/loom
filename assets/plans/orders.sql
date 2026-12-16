SET threads=1;
CREATE TEMP TABLE orders(customer INTEGER NOT NULL, amount INTEGER, paid BOOLEAN NOT NULL);
INSERT INTO orders VALUES (1, 15, true), (1, 5, true), (2, 10, true), (2, 10, true),
    (2, 50, false), (3, NULL, true), (4, -7, true), (4, 6, true), (5, 25, true),
    (6, 7, true), (8, 1, true);
CREATE TEMP TABLE customers(id INTEGER NOT NULL, region VARCHAR NOT NULL);
INSERT INTO customers VALUES (1,'east'), (2,'north'), (3,'south'), (4,'west'),
    (5,'east'), (6,'north'), (7,'central');
