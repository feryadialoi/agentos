import unittest

from stockroom import NotEnough, Stockroom


class Hidden(unittest.TestCase):
    def test_a_repeated_call_works_when_nothing_is_left(self):
        room = Stockroom({"bulb": 5})
        room.reserve("A1", 1, "bulb", 5)
        room.reserve("A1", 1, "bulb", 5)
        self.assertEqual(room.free("bulb"), 0)

    def test_lines_of_other_orders_are_other_lines(self):
        room = Stockroom({"bulb": 5})
        room.reserve("A1", 1, "bulb", 2)
        room.reserve("A2", 1, "bulb", 2)
        self.assertEqual(room.free("bulb"), 1)

    def test_a_repeated_call_ships_once(self):
        room = Stockroom({"bulb": 5})
        room.reserve("A1", 1, "bulb", 2)
        room.reserve("A1", 1, "bulb", 2)
        room.ship("A1")
        self.assertEqual((room.stock["bulb"], room.free("bulb")), (3, 3))

    def test_a_refused_line_can_be_tried_again(self):
        room = Stockroom({"bulb": 1})
        with self.assertRaises(NotEnough):
            room.reserve("A1", 1, "bulb", 2)
        room.stock["bulb"] = 2
        room.reserve("A1", 1, "bulb", 2)
        self.assertEqual(room.free("bulb"), 0)


if __name__ == "__main__":
    unittest.main()
