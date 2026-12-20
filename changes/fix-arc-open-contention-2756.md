Database setup now shares one five-second lock wait across all steps. If another process finishes setup as the wait ends, Ouro can open the database without waiting for the next writer.
