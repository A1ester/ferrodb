CREATE TABLE customers (id INT PRIMARY KEY, name TEXT, city TEXT, tier TEXT);
INSERT INTO customers VALUES
    (1, 'Mina Park', 'Seoul', 'Gold'),
    (2, 'Alex Lee', 'Singapore', 'Silver'),
    (3, 'Amir Singh', 'London', 'Basic'),
    (4, 'Clara Jones', 'Portland', 'Gold'),
    (5, 'Kai Lin', 'Taipei', 'Silver'),
    (6, 'Maya Chen', 'Shanghai', 'Gold'),
    (7, 'Ana Silva', 'Lisbon', 'Basic'),
    (8, 'Leo Reed', 'Toronto', 'Silver');

CREATE TABLE products (id INT PRIMARY KEY, name TEXT, price FLOAT, stock INT);
INSERT INTO products VALUES
    (1, 'Studio monitor', 299.00, 38),
    (2, 'Mechanical keyboard', 119.00, 84),
    (3, 'USB hub', 34.50, 126),
    (4, 'Trackpad', 89.90, 45),
    (5, 'Laptop stand', 69.00, 60),
    (6, 'Desk mat', 24.95, 154),
    (7, 'Charging cable', 12.00, 220),
    (8, 'Webcam', 99.00, 19);

CREATE TABLE orders (id INT PRIMARY KEY, customer_id INT, amount FLOAT, status TEXT);
INSERT INTO orders VALUES
    (1, 4, 119.00, 'Shipped'), (2, 1, 34.50, 'Paid'),
    (3, 7, 299.00, 'Pending'), (4, 3, 89.90, 'Shipped'),
    (5, 2, 69.00, 'Paid'), (6, 1, 12.00, 'Refunded'),
    (7, 5, 24.95, 'Paid'), (8, 8, 99.00, 'Shipped'),
    (9, 6, 131.00, 'Pending'), (10, 3, 168.00, 'Paid'),
    (11, 2, 299.00, 'Shipped'), (12, 4, 123.95, 'Paid'),
    (13, 8, 119.00, 'Paid'), (14, 6, 299.00, 'Shipped'),
    (15, 1, 89.90, 'Pending'), (16, 7, 36.95, 'Refunded'),
    (17, 6, 168.00, 'Shipped'), (18, 2, 218.00, 'Paid'),
    (19, 8, 24.95, 'Pending'), (20, 3, 34.50, 'Paid'),
    (21, 5, 99.00, 'Shipped'), (22, 7, 69.00, 'Shipped'),
    (23, 1, 218.00, 'Pending'), (24, 6, 418.00, 'Paid');
CREATE INDEX idx_orders_status_amount ON orders (status, amount);
SELECT * FROM orders ORDER BY id;
