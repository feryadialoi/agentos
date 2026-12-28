"""Reserves goods for orders."""


class NotEnough(Exception):
    pass


class Stockroom:
    def __init__(self, stock):
        self.stock = dict(stock)
        # Order to a list of (line, article, quantity).
        self.reserved = {}

    def free(self, article):
        taken = sum(
            quantity
            for lines in self.reserved.values()
            for _, name, quantity in lines
            if name == article
        )
        return self.stock.get(article, 0) - taken

    def reserve(self, order, line, article, quantity):
        """Reserves the goods of one line of an order, once."""
        if any(known == line for known, _, _ in self.reserved.get(order, [])):
            return
        if quantity > self.free(article):
            raise NotEnough(f"{article}: {self.free(article)} left")
        self.reserved.setdefault(order, []).append((line, article, quantity))

    def cancel(self, order):
        """Frees what an order had reserved."""
        self.reserved.pop(order, None)

    def ship(self, order):
        """The goods leave the house."""
        for _, article, quantity in self.reserved.pop(order, []):
            self.stock[article] -= quantity
