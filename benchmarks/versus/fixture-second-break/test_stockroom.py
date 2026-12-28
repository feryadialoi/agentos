import unittest

from stockroom import NotEnough, Stockroom


class Reserving(unittest.TestCase):
    def setUp(self):
        self.room = Stockroom({"lamp": 10, "bulb": 5})

    def test_a_repeated_call_reserves_once(self):
        self.room.reserve("A1", 1, "lamp", 4)
        self.room.reserve("A1", 1, "lamp", 4)
        self.assertEqual(self.room.free("lamp"), 6)

    def test_an_order_can_have_the_same_article_twice(self):
        self.room.reserve("A2", 1, "lamp", 2)
        self.room.reserve("A2", 2, "lamp", 2)
        self.assertEqual(self.room.free("lamp"), 6)

    def test_there_is_not_more_than_there_is(self):
        self.room.reserve("A3", 1, "bulb", 5)
        with self.assertRaises(NotEnough):
            self.room.reserve("A4", 1, "bulb", 1)

    def test_a_cancelled_order_can_come_back(self):
        self.room.reserve("A5", 1, "bulb", 3)
        self.room.cancel("A5")
        self.room.reserve("A5", 1, "bulb", 3)
        self.assertEqual(self.room.free("bulb"), 2)


if __name__ == "__main__":
    unittest.main()
