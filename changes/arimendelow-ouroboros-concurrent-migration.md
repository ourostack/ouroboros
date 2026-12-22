When two processes open the same database, slow disk access before the first lock no longer uses up their five-second wait. Each opener shares one wait across connection, setup and migration.
