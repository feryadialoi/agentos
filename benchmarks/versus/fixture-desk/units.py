MINUTES = {"hour": 60, "day": 1440}


def minutes(number, unit):
    return number * MINUTES[unit]
